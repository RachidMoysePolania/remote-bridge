#![cfg(target_os = "android")]

use crate::engine::{map_mouse_btn, map_quality, map_special_key, MobileBridgeEngine};
use jni::{
    objects::{JClass, JString},
    sys::{jboolean, jbyteArray, jfloat, jint, jlong, jstring},
    JNIEnv,
};
use protocol::{InputEvent, PowerCommand, SystemTelemetry, TerminalInput};
use std::path::PathBuf;
use uuid::Uuid;

fn get_str(env: &mut JNIEnv, s: JString) -> String {
    if s.is_null() {
        return String::new();
    }
    env.get_string(&s).map(|v| v.into()).unwrap_or_default()
}

fn j_ok<T: serde::Serialize>(env: &JNIEnv, val: &T) -> jstring {
    let s = serde_json::json!({ "ok": true, "data": val }).to_string();
    env.new_string(s).map(|v| v.into_raw()).unwrap_or(std::ptr::null_mut())
}

fn j_err(env: &JNIEnv, msg: impl ToString) -> jstring {
    let s = serde_json::json!({ "ok": false, "error": msg.to_string() }).to_string();
    env.new_string(s).map(|v| v.into_raw()).unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_createEngine(
    mut env: JNIEnv,
    _class: JClass,
    data_dir: JString,
    shared_dir: JString,
    device_name: JString,
) -> jlong {
    let data = PathBuf::from(get_str(&mut env, data_dir));
    let shared = PathBuf::from(get_str(&mut env, shared_dir));
    let dev = get_str(&mut env, device_name);
    match MobileBridgeEngine::new(data, shared, dev, "android".to_string()) {
        Ok(engine) => Box::into_raw(Box::new(engine)) as jlong,
        Err(_) => 0,
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_destroyEngine(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle != 0 {
        unsafe {
            let boxed = Box::from_raw(handle as *mut MobileBridgeEngine);
            boxed.disconnect();
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_connect(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    target: JString,
    token: JString,
    fingerprint: JString,
    trust_new_cert: jboolean,
    enable_client: jboolean,
    enable_controller: jboolean,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    let tgt = get_str(&mut env, target);
    let tok = get_str(&mut env, token);
    let fp = get_str(&mut env, fingerprint);
    match eng.connect(
        &tgt,
        if tok.is_empty() { None } else { Some(tok.as_str()) },
        if fp.is_empty() { None } else { Some(fp.as_str()) },
        trust_new_cert != 0,
        enable_client != 0,
        enable_controller != 0,
    ) {
        Ok(msg) => j_ok(&env, &msg),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_disconnect(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.disconnect();
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_statusJson(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    j_ok(&env, &eng.status())
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_updateTelemetry(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    cpu_percent: jfloat,
    mem_used_mb: jlong,
    mem_total_mb: jlong,
    disk_free_gb: jlong,
    disk_total_gb: jlong,
    battery_percent: jint,
    charging: jint,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.update_telemetry(SystemTelemetry {
            cpu_percent,
            mem_used_mb: mem_used_mb.max(0) as u64,
            mem_total_mb: mem_total_mb.max(0) as u64,
            disk_free_gb: disk_free_gb.max(0) as u64,
            disk_total_gb: disk_total_gb.max(0) as u64,
            battery_percent: if battery_percent >= 0 {
                Some(battery_percent.min(100) as u8)
            } else {
                None
            },
            charging: if charging < 0 { None } else { Some(charging != 0) },
        });
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_pushLocalClipboard(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    text: JString,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.push_local_clipboard(get_str(&mut env, text));
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_pollIncomingClipboard(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return std::ptr::null_mut();
    };
    match eng.poll_incoming_clipboard() {
        Some(t) => env.new_string(t).map(|v| v.into_raw()).unwrap_or(std::ptr::null_mut()),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_pushScreenFrame(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    width: jint,
    height: jint,
    jpeg_bytes: jni::objects::JByteArray,
) {
    if width <= 0 || height <= 0 || jpeg_bytes.is_null() {
        return;
    }
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        if let Ok(bytes) = env.convert_byte_array(jpeg_bytes) {
            eng.push_screen_frame(width as u32, height as u32, bytes);
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_pollIncomingRdpInputsJson(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return std::ptr::null_mut();
    };
    let events = eng.poll_incoming_rdp_inputs();
    if events.is_empty() {
        return std::ptr::null_mut();
    }
    j_ok(&env, &events)
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_listClientsJson(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    match eng.list_clients() {
        Ok(list) => j_ok(&env, &list),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_sendPower(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    target_id: JString,
    action: JString,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    let Ok(id) = Uuid::parse_str(&get_str(&mut env, target_id)) else {
        return j_err(&env, "Invalid UUID");
    };
    let cmd = match get_str(&mut env, action).to_lowercase().as_str() {
        "lock" => PowerCommand::LockScreen,
        "wake" => PowerCommand::WakeDisplay,
        "sleep" => PowerCommand::Sleep,
        other => return j_err(&env, format!("Unknown power action: {}", other)),
    };
    match eng.send_power(id, cmd) {
        Ok(msg) => j_ok(&env, &msg),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_listRemoteFilesJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    target_id: JString,
    rel_path: JString,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    let Ok(id) = Uuid::parse_str(&get_str(&mut env, target_id)) else {
        return j_err(&env, "Invalid UUID");
    };
    let path = get_str(&mut env, rel_path);
    match eng.list_remote_files(id, path) {
        Ok(fl) => j_ok(&env, &fl),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_downloadRemoteFile(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    target_id: JString,
    rel_path: JString,
    dest_path: JString,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    let Ok(id) = Uuid::parse_str(&get_str(&mut env, target_id)) else {
        return j_err(&env, "Invalid UUID");
    };
    let rel = get_str(&mut env, rel_path);
    let dest = PathBuf::from(get_str(&mut env, dest_path));
    match eng.download_remote_file(id, rel, dest) {
        Ok(bytes) => j_ok(&env, &bytes),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_uploadRemoteFile(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    target_id: JString,
    rel_dir: JString,
    local_path: JString,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    let Ok(id) = Uuid::parse_str(&get_str(&mut env, target_id)) else {
        return j_err(&env, "Invalid UUID");
    };
    let dir = get_str(&mut env, rel_dir);
    let local = PathBuf::from(get_str(&mut env, local_path));
    match eng.upload_remote_file(id, dir, local) {
        Ok(msg) => j_ok(&env, &msg),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_terminalOpen(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    target_id: JString,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    let Ok(id) = Uuid::parse_str(&get_str(&mut env, target_id)) else {
        return j_err(&env, "Invalid UUID");
    };
    match eng.open_terminal(id) {
        Ok(()) => j_ok(&env, &"Terminal opened"),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_terminalSend(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    command: JString,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    let cmd = get_str(&mut env, command);
    match eng.send_terminal_input(TerminalInput::Command(cmd)) {
        Ok(()) => j_ok(&env, &true),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_terminalInterrupt(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    match eng.send_terminal_input(TerminalInput::Interrupt) {
        Ok(()) => j_ok(&env, &true),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_terminalPollOutput(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return std::ptr::null_mut();
    };
    match eng.poll_terminal_output() {
        Some(t) => env.new_string(t).map(|v| v.into_raw()).unwrap_or(std::ptr::null_mut()),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_terminalClose(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.close_terminal();
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpOpen(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    target_id: JString,
) -> jstring {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return j_err(&env, "Engine not initialized");
    };
    let Ok(id) = Uuid::parse_str(&get_str(&mut env, target_id)) else {
        return j_err(&env, "Invalid UUID");
    };
    match eng.open_rdp(id) {
        Ok(()) => j_ok(&env, &"RDP opened"),
        Err(e) => j_err(&env, e),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpPollJpeg(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jbyteArray {
    let Some(eng) = (unsafe { (handle as *const MobileBridgeEngine).as_ref() }) else {
        return std::ptr::null_mut();
    };
    match eng.poll_rdp_jpeg() {
        Some(bytes) => env
            .byte_array_from_slice(&bytes)
            .map(|a| a.into_raw())
            .unwrap_or(std::ptr::null_mut()),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpMouseMove(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    x_norm: jfloat,
    y_norm: jfloat,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.send_rdp_input(InputEvent::MouseMove {
            x_norm: x_norm.clamp(0.0, 1.0),
            y_norm: y_norm.clamp(0.0, 1.0),
        });
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpMouseButton(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    button: jint,
    down: jboolean,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        let btn = map_mouse_btn(button as u8);
        eng.send_rdp_input(if down != 0 {
            InputEvent::MouseDown { button: btn }
        } else {
            InputEvent::MouseUp { button: btn }
        });
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpScroll(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
    dx: jfloat,
    dy: jfloat,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.send_rdp_input(InputEvent::MouseScroll {
            delta_x: dx,
            delta_y: dy,
        });
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpSendText(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    text: JString,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.send_rdp_input(InputEvent::PasteText {
            text: get_str(&mut env, text),
        });
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpSpecialKey(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    key_name: JString,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        if let Some(key) = map_special_key(&get_str(&mut env, key_name)) {
            eng.send_rdp_input(InputEvent::SpecialKeyPress { key });
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpSetQuality(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
    quality: JString,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.send_rdp_input(InputEvent::SetQuality(map_quality(&get_str(
            &mut env, quality,
        ))));
    }
}

#[no_mangle]
pub extern "system" fn Java_com_remotebridge_mobile_NativeBridge_rdpClose(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if let Some(eng) = unsafe { (handle as *const MobileBridgeEngine).as_ref() } {
        eng.close_rdp();
    }
}

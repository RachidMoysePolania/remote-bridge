use crate::engine::{map_mouse_btn, map_quality, map_special_key, MobileBridgeEngine};
use protocol::{InputEvent, PowerCommand, SystemTelemetry, TerminalInput};
use std::{
    ffi::{CStr, CString},
    os::raw::c_char,
    path::PathBuf,
    ptr,
};
use uuid::Uuid;

pub struct RbEngine(pub MobileBridgeEngine);

#[repr(C)]
pub struct RbByteBuffer {
    pub ptr: *mut u8,
    pub len: usize,
    pub cap: usize,
}

fn cstr_opt(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(p).to_str().ok().map(|s| s.to_string()) }
}

fn into_c_string(s: String) -> *mut c_char {
    CString::new(s.replace('\0', ""))
        .unwrap_or_else(|_| CString::new("").unwrap())
        .into_raw()
}

fn ok_json<T: serde::Serialize>(val: &T) -> *mut c_char {
    into_c_string(
        serde_json::json!({ "ok": true, "data": val }).to_string(),
    )
}

fn err_json(msg: impl ToString) -> *mut c_char {
    into_c_string(
        serde_json::json!({ "ok": false, "error": msg.to_string() }).to_string(),
    )
}

#[no_mangle]
pub extern "C" fn rb_engine_new(
    data_dir: *const c_char,
    shared_dir: *const c_char,
    device_name: *const c_char,
    os_name: *const c_char,
) -> *mut RbEngine {
    let data = PathBuf::from(cstr_opt(data_dir).unwrap_or_else(|| ".".to_string()));
    let shared = PathBuf::from(cstr_opt(shared_dir).unwrap_or_else(|| ".".to_string()));
    let dev = cstr_opt(device_name).unwrap_or_else(|| "MobileDevice".to_string());
    let os = cstr_opt(os_name).unwrap_or_else(|| "mobile".to_string());

    match MobileBridgeEngine::new(data, shared, dev, os) {
        Ok(engine) => Box::into_raw(Box::new(RbEngine(engine))),
        Err(_) => ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn rb_engine_free(engine: *mut RbEngine) {
    if !engine.is_null() {
        unsafe {
            let boxed = Box::from_raw(engine);
            boxed.0.disconnect();
        }
    }
}

#[no_mangle]
pub extern "C" fn rb_free_string(ptr: *mut c_char) {
    if !ptr.is_null() {
        unsafe {
            let _ = CString::from_raw(ptr);
        }
    }
}

#[no_mangle]
pub extern "C" fn rb_free_bytes(buf: RbByteBuffer) {
    if !buf.ptr.is_null() && buf.cap > 0 {
        unsafe {
            let _ = Vec::from_raw_parts(buf.ptr, buf.len, buf.cap);
        }
    }
}

#[no_mangle]
pub extern "C" fn rb_connect(
    engine: *mut RbEngine,
    target: *const c_char,
    token: *const c_char,
    fingerprint: *const c_char,
    trust_new_cert: bool,
    enable_client: bool,
    enable_controller: bool,
) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let tgt = cstr_opt(target).unwrap_or_default();
    let tok = cstr_opt(token);
    let fp = cstr_opt(fingerprint);
    match eng.0.connect(
        &tgt,
        tok.as_deref(),
        fp.as_deref(),
        trust_new_cert,
        enable_client,
        enable_controller,
    ) {
        Ok(msg) => ok_json(&msg),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_disconnect(engine: *mut RbEngine) {
    if let Some(eng) = unsafe { engine.as_ref() } {
        eng.0.disconnect();
    }
}

#[no_mangle]
pub extern "C" fn rb_status_json(engine: *mut RbEngine) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    ok_json(&eng.0.status())
}

#[no_mangle]
pub extern "C" fn rb_update_telemetry(
    engine: *mut RbEngine,
    cpu_percent: f32,
    mem_used_mb: u64,
    mem_total_mb: u64,
    disk_free_gb: u64,
    disk_total_gb: u64,
    battery_percent: i32,
    charging: i32,
) {
    if let Some(eng) = unsafe { engine.as_ref() } {
        eng.0.update_telemetry(SystemTelemetry {
            cpu_percent,
            mem_used_mb,
            mem_total_mb,
            disk_free_gb,
            disk_total_gb,
            battery_percent: if battery_percent >= 0 {
                Some(battery_percent.min(100) as u8)
            } else {
                None
            },
            charging: if charging < 0 {
                None
            } else {
                Some(charging != 0)
            },
        });
    }
}

#[no_mangle]
pub extern "C" fn rb_push_local_clipboard(engine: *mut RbEngine, text: *const c_char) {
    if let (Some(eng), Some(txt)) = (unsafe { engine.as_ref() }, cstr_opt(text)) {
        eng.0.push_local_clipboard(txt);
    }
}

#[no_mangle]
pub extern "C" fn rb_poll_incoming_clipboard(engine: *mut RbEngine) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return ptr::null_mut();
    };
    match eng.0.poll_incoming_clipboard() {
        Some(text) => into_c_string(text),
        None => ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn rb_list_clients_json(engine: *mut RbEngine) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    match eng.0.list_clients() {
        Ok(list) => ok_json(&list),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_send_power(
    engine: *mut RbEngine,
    target_id: *const c_char,
    action: *const c_char,
) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let Ok(id) = Uuid::parse_str(&cstr_opt(target_id).unwrap_or_default()) else {
        return err_json("Invalid target_id UUID");
    };
    let cmd = match cstr_opt(action).unwrap_or_default().to_lowercase().as_str() {
        "lock" => PowerCommand::LockScreen,
        "wake" => PowerCommand::WakeDisplay,
        "sleep" => PowerCommand::Sleep,
        other => return err_json(format!("Unknown power action: {}", other)),
    };
    match eng.0.send_power(id, cmd) {
        Ok(msg) => ok_json(&msg),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_controller_clipboard_push(
    engine: *mut RbEngine,
    target_id: *const c_char,
    text: *const c_char,
) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let Ok(id) = Uuid::parse_str(&cstr_opt(target_id).unwrap_or_default()) else {
        return err_json("Invalid target_id UUID");
    };
    let txt = cstr_opt(text).unwrap_or_default();
    match eng.0.controller_clipboard_push(id, txt) {
        Ok(msg) => ok_json(&msg),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_list_remote_files_json(
    engine: *mut RbEngine,
    target_id: *const c_char,
    rel_path: *const c_char,
) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let Ok(id) = Uuid::parse_str(&cstr_opt(target_id).unwrap_or_default()) else {
        return err_json("Invalid target_id UUID");
    };
    let path = cstr_opt(rel_path).unwrap_or_default();
    match eng.0.list_remote_files(id, path) {
        Ok(fl) => ok_json(&fl),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_download_remote_file(
    engine: *mut RbEngine,
    target_id: *const c_char,
    rel_path: *const c_char,
    dest_path: *const c_char,
) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let Ok(id) = Uuid::parse_str(&cstr_opt(target_id).unwrap_or_default()) else {
        return err_json("Invalid target_id UUID");
    };
    let rel = cstr_opt(rel_path).unwrap_or_default();
    let dest = PathBuf::from(cstr_opt(dest_path).unwrap_or_default());
    match eng.0.download_remote_file(id, rel, dest) {
        Ok(bytes) => ok_json(&bytes),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_upload_remote_file(
    engine: *mut RbEngine,
    target_id: *const c_char,
    rel_dir: *const c_char,
    local_path: *const c_char,
) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let Ok(id) = Uuid::parse_str(&cstr_opt(target_id).unwrap_or_default()) else {
        return err_json("Invalid target_id UUID");
    };
    let dir = cstr_opt(rel_dir).unwrap_or_default();
    let local = PathBuf::from(cstr_opt(local_path).unwrap_or_default());
    match eng.0.upload_remote_file(id, dir, local) {
        Ok(msg) => ok_json(&msg),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_terminal_open(engine: *mut RbEngine, target_id: *const c_char) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let Ok(id) = Uuid::parse_str(&cstr_opt(target_id).unwrap_or_default()) else {
        return err_json("Invalid target_id UUID");
    };
    match eng.0.open_terminal(id) {
        Ok(()) => ok_json(&"Terminal opened"),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_terminal_send(engine: *mut RbEngine, command: *const c_char) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let cmd = cstr_opt(command).unwrap_or_default();
    match eng.0.send_terminal_input(TerminalInput::Command(cmd)) {
        Ok(()) => ok_json(&true),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_terminal_send_raw(
    engine: *mut RbEngine,
    data: *const u8,
    len: usize,
) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    if data.is_null() || len == 0 {
        return ok_json(&true);
    }
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    match eng
        .0
        .send_terminal_input(TerminalInput::RawBytes(slice.to_vec()))
    {
        Ok(()) => ok_json(&true),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_terminal_interrupt(engine: *mut RbEngine) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    match eng.0.send_terminal_input(TerminalInput::Interrupt) {
        Ok(()) => ok_json(&true),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_terminal_poll_output(engine: *mut RbEngine) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return ptr::null_mut();
    };
    match eng.0.poll_terminal_output() {
        Some(out) => into_c_string(out),
        None => ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn rb_terminal_close(engine: *mut RbEngine) {
    if let Some(eng) = unsafe { engine.as_ref() } {
        eng.0.close_terminal();
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_open(engine: *mut RbEngine, target_id: *const c_char) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return err_json("Engine is null");
    };
    let Ok(id) = Uuid::parse_str(&cstr_opt(target_id).unwrap_or_default()) else {
        return err_json("Invalid target_id UUID");
    };
    match eng.0.open_rdp(id) {
        Ok(()) => ok_json(&"RDP opened"),
        Err(e) => err_json(e),
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_poll_jpeg(engine: *mut RbEngine) -> RbByteBuffer {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return RbByteBuffer {
            ptr: ptr::null_mut(),
            len: 0,
            cap: 0,
        };
    };
    match eng.0.poll_rdp_jpeg() {
        Some(mut bytes) => {
            let buf = RbByteBuffer {
                ptr: bytes.as_mut_ptr(),
                len: bytes.len(),
                cap: bytes.capacity(),
            };
            std::mem::forget(bytes);
            buf
        }
        None => RbByteBuffer {
            ptr: ptr::null_mut(),
            len: 0,
            cap: 0,
        },
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_mouse_move(engine: *mut RbEngine, x_norm: f32, y_norm: f32) {
    if let Some(eng) = unsafe { engine.as_ref() } {
        eng.0.send_rdp_input(InputEvent::MouseMove {
            x_norm: x_norm.clamp(0.0, 1.0),
            y_norm: y_norm.clamp(0.0, 1.0),
        });
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_mouse_button(engine: *mut RbEngine, button: u8, down: bool) {
    if let Some(eng) = unsafe { engine.as_ref() } {
        let btn = map_mouse_btn(button);
        let ev = if down {
            InputEvent::MouseDown { button: btn }
        } else {
            InputEvent::MouseUp { button: btn }
        };
        eng.0.send_rdp_input(ev);
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_scroll(engine: *mut RbEngine, dx: f32, dy: f32) {
    if let Some(eng) = unsafe { engine.as_ref() } {
        eng.0.send_rdp_input(InputEvent::MouseScroll {
            delta_x: dx,
            delta_y: dy,
        });
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_send_text(engine: *mut RbEngine, text: *const c_char) {
    if let (Some(eng), Some(txt)) = (unsafe { engine.as_ref() }, cstr_opt(text)) {
        eng.0.send_rdp_input(InputEvent::PasteText { text: txt });
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_special_key(engine: *mut RbEngine, key_name: *const c_char) {
    if let (Some(eng), Some(name)) = (unsafe { engine.as_ref() }, cstr_opt(key_name)) {
        if let Some(key) = map_special_key(&name) {
            eng.0.send_rdp_input(InputEvent::SpecialKeyPress { key });
        }
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_set_quality(engine: *mut RbEngine, quality: *const c_char) {
    if let (Some(eng), Some(q)) = (unsafe { engine.as_ref() }, cstr_opt(quality)) {
        eng.0
            .send_rdp_input(InputEvent::SetQuality(map_quality(&q)));
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_switch_monitor(engine: *mut RbEngine, index: u8) {
    if let Some(eng) = unsafe { engine.as_ref() } {
        eng.0.send_rdp_input(InputEvent::SwitchMonitor(index));
    }
}

#[no_mangle]
pub extern "C" fn rb_rdp_close(engine: *mut RbEngine) {
    if let Some(eng) = unsafe { engine.as_ref() } {
        eng.0.close_rdp();
    }
}

#[no_mangle]
pub extern "C" fn rb_push_screen_frame(
    engine: *mut RbEngine,
    width: u32,
    height: u32,
    jpeg_ptr: *const u8,
    jpeg_len: usize,
) {
    if jpeg_ptr.is_null() || jpeg_len == 0 {
        return;
    }
    if let Some(eng) = unsafe { engine.as_ref() } {
        let bytes = unsafe { std::slice::from_raw_parts(jpeg_ptr, jpeg_len) }.to_vec();
        eng.0.push_screen_frame(width, height, bytes);
    }
}

#[no_mangle]
pub extern "C" fn rb_poll_incoming_rdp_inputs_json(engine: *mut RbEngine) -> *mut c_char {
    let Some(eng) = (unsafe { engine.as_ref() }) else {
        return ptr::null_mut();
    };
    let events = eng.0.poll_incoming_rdp_inputs();
    if events.is_empty() {
        return ptr::null_mut();
    }
    ok_json(&events)
}

use anyhow::Result;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use dav_server::{fakels::FakeLs, localfs::LocalFs, DavHandler};
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use http_body_util::BodyExt;
use hyper::{
    body::{Body, Bytes, Frame as HyperFrame, Incoming},
    service::service_fn,
    Request, Response,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder,
};
use image::codecs::jpeg::JpegEncoder;
use protocol::{
    AudioPacket, CameraPacket, ClientInfo, ControlMessage, InputEvent, MouseBtn, RemoteShortcut,
    SpecialKey, StreamRequest, VideoFrame,
};
use quinn::{ClientConfig, Endpoint, RecvStream, SendStream};
use std::{
    collections::VecDeque,
    convert::Infallible,
    net::SocketAddr,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicI32, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;
use xcap::Monitor;

/// Cuerpo HTTP con longitud exacta para evitar Transfer-Encoding: chunked en Windows WebClient (MRxDAV)
struct ExactBytesBody(Option<Bytes>);

impl Body for ExactBytesBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<HyperFrame<Self::Data>, Self::Error>>> {
        Poll::Ready(self.0.take().map(|b| Ok(HyperFrame::data(b))))
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_none()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        let len = self.0.as_ref().map(|b| b.len() as u64).unwrap_or(0);
        hyper::body::SizeHint::with_exact(len)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .unwrap();

    let _system_awake = keepawake::Builder::default()
        .idle(true)
        .sleep(true)
        .reason("Remote Bridge Client Active")
        .app_name("RemoteBridgeClient")
        .create()
        .ok();

    let server_addr_str = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "127.0.0.1:4433".to_string());
    let server_addr: SocketAddr = server_addr_str.parse()?;

    let webdav_root = std::env::args()
        .nth(2)
        .map(PathBuf::from)
        .unwrap_or(std::env::current_dir()?);

    let webdav_addr = start_local_webdav(webdav_root.clone()).await?;
    println!(
        "📂 Servicio WebDAV listo en {} (Carpeta: {})",
        webdav_addr,
        webdav_root.display()
    );

    let info = ClientInfo {
        id: Uuid::new_v4(),
        hostname: hostname::get()?.to_string_lossy().into_owned(),
        os: std::env::consts::OS.to_string(),
    };

    let client_config = configure_client()?;
    let mut endpoint = Endpoint::client("0.0.0.0:0".parse()?)?;
    endpoint.set_default_client_config(client_config);

    loop {
        println!("🔄 Conectando al servidor en {}...", server_addr);
        match connect_and_run(&endpoint, server_addr, &info, webdav_addr).await {
            Ok(_) => println!("Conexión cerrada limpiamente."),
            Err(e) => eprintln!("⚠️ Conexión perdida ({}). Reintentando en 5s...", e),
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

async fn connect_and_run(
    endpoint: &Endpoint,
    server_addr: SocketAddr,
    info: &ClientInfo,
    webdav_addr: SocketAddr,
) -> Result<()> {
    let conn = endpoint.connect(server_addr, "localhost")?.await?;
    println!("🔒 Túnel QUIC establecido con {}", server_addr);

    let (mut send, mut recv) = conn.open_bi().await?;
    let msg = bincode::serialize(&ControlMessage::Register(info.clone()))?;
    send.write_all(&msg).await?;
    send.finish()?;

    let reply_buf = recv.read_to_end(4096).await?;
    let _reply: ControlMessage = bincode::deserialize(&reply_buf)?;
    println!("✅ Registrado como {} ({})", info.hostname, info.id);

    let conn_uni = conn.clone();
    tokio::spawn(async move {
        while let Ok(recv) = conn_uni.accept_uni().await {
            tokio::spawn(async move {
                let _ = handle_uni_stream(recv).await;
            });
        }
    });

    loop {
        let (send, recv) = conn.accept_bi().await?;
        tokio::spawn(async move {
            if let Err(e) = handle_server_stream(send, recv, webdav_addr).await {
                eprintln!("Error en stream bidireccional: {}", e);
            }
        });
    }
}

async fn handle_server_stream(
    mut send: SendStream,
    mut recv: RecvStream,
    webdav_addr: SocketAddr,
) -> Result<()> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;

    let mut header_buf = vec![0u8; len];
    recv.read_exact(&mut header_buf).await?;
    let req: StreamRequest = bincode::deserialize(&header_buf)?;

    match req {
        StreamRequest::SocksConnect { host, port } => {
            let target = format!("{}:{}", host, port);
            match TcpStream::connect(&target).await {
                Ok(mut tcp_stream) => {
                    send.write_all(&[0x00]).await?;
                    let mut quic_stream = tokio::io::join(recv, send);
                    let _ = tokio::io::copy_bidirectional(&mut quic_stream, &mut tcp_stream).await;
                }
                Err(_) => {
                    send.write_all(&[0x01]).await?;
                    send.finish()?;
                }
            }
        }
        StreamRequest::FileSystem => {
            let mut dav_stream = TcpStream::connect(webdav_addr).await?;
            let mut quic_stream = tokio::io::join(recv, send);
            let _ = tokio::io::copy_bidirectional(&mut quic_stream, &mut dav_stream).await;
        }
        StreamRequest::RemoteDesktop => {
            handle_remote_desktop(send, recv).await?;
        }
        _ => {}
    }

    Ok(())
}

async fn handle_remote_desktop(mut send: SendStream, mut recv: RecvStream) -> Result<()> {
    println!("🖥️ Escritorio remoto iniciado");

    let _display_awake = keepawake::Builder::default()
        .display(true)
        .idle(true)
        .sleep(true)
        .reason("Remote Desktop Stream Active")
        .app_name("RemoteBridgeClient")
        .create()
        .ok();

    let screen_w = Arc::new(AtomicI32::new(1920));
    let screen_h = Arc::new(AtomicI32::new(1080));

    let in_w = screen_w.clone();
    let in_h = screen_h.clone();
    let input_task = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut enigo = Enigo::new(&Settings::default())?;
        let rt = tokio::runtime::Handle::current();
        let mut scroll_acc_x: f32 = 0.0;
        let mut scroll_acc_y: f32 = 0.0;

        loop {
            let mut len_buf = [0u8; 4];
            if rt.block_on(recv.read_exact(&mut len_buf)).is_err() {
                break;
            }
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut buf = vec![0u8; len];
            if rt.block_on(recv.read_exact(&mut buf)).is_err() {
                break;
            }

            if let Ok(event) = bincode::deserialize::<InputEvent>(&buf) {
                match event {
                    InputEvent::MouseMove { x_norm, y_norm } => {
                        let w = in_w.load(Ordering::Relaxed);
                        let h = in_h.load(Ordering::Relaxed);
                        let x = (x_norm * w as f32) as i32;
                        let y = (y_norm * h as f32) as i32;
                        let _ = enigo.move_mouse(x, y, Coordinate::Abs);
                    }
                    InputEvent::MouseDown { button } => {
                        let _ = enigo.button(map_mouse_btn(button), Direction::Press);
                    }
                    InputEvent::MouseUp { button } => {
                        let _ = enigo.button(map_mouse_btn(button), Direction::Release);
                    }
                    InputEvent::MouseScroll { delta_x, delta_y } => {
                        scroll_acc_x += delta_x;
                        scroll_acc_y += delta_y;

                        let steps_x = scroll_acc_x.trunc() as i32;
                        if steps_x != 0 {
                            scroll_acc_x -= steps_x as f32;
                            let _ = enigo.scroll(-steps_x, Axis::Horizontal);
                        }

                        let steps_y = scroll_acc_y.trunc() as i32;
                        if steps_y != 0 {
                            scroll_acc_y -= steps_y as f32;
                            let _ = enigo.scroll(-steps_y, Axis::Vertical);
                        }
                    }
                    InputEvent::KeyPress { key_char } => {
                        let _ = enigo.text(&key_char.to_string());
                    }
                    InputEvent::SpecialKeyPress { key } => {
                        let _ = enigo.key(map_enigo_special_key(key), Direction::Click);
                    }
                    InputEvent::PasteText { text } => {
                        let _ = enigo.text(&text);
                    }
                    InputEvent::Shortcut(sc) => {
                        execute_os_shortcut(&mut enigo, sc);
                    }
                    InputEvent::KeyCombo {
                        ctrl,
                        alt,
                        shift,
                        meta,
                        key_char,
                    } => {
                        if ctrl {
                            let _ = enigo.key(Key::Control, Direction::Press);
                        }
                        if alt {
                            let _ = enigo.key(Key::Alt, Direction::Press);
                        }
                        if shift {
                            let _ = enigo.key(Key::Shift, Direction::Press);
                        }
                        if meta {
                            let _ = enigo.key(Key::Meta, Direction::Press);
                        }

                        let _ = enigo.key(Key::Unicode(key_char), Direction::Click);

                        if meta {
                            let _ = enigo.key(Key::Meta, Direction::Release);
                        }
                        if shift {
                            let _ = enigo.key(Key::Shift, Direction::Release);
                        }
                        if alt {
                            let _ = enigo.key(Key::Alt, Direction::Release);
                        }
                        if ctrl {
                            let _ = enigo.key(Key::Control, Direction::Release);
                        }
                    }
                }
            }
        }
        Ok(())
    });

    let cap_w = screen_w.clone();
    let cap_h = screen_h.clone();
    let capture_task = tokio::task::spawn_blocking(move || -> Result<()> {
        let rt = tokio::runtime::Handle::current();
        let mut active_monitor: Option<Monitor> = None;

        loop {
            let start = std::time::Instant::now();

            if active_monitor.is_none() {
                if let Ok(monitors) = Monitor::all() {
                    if let Some(m) = monitors.into_iter().next() {
                        if let (Ok(w), Ok(h)) = (m.width(), m.height()) {
                            cap_w.store(w as i32, Ordering::Relaxed);
                            cap_h.store(h as i32, Ordering::Relaxed);
                            println!("🖥️ Monitor activo detectado: {}x{}", w, h);
                        }
                        active_monitor = Some(m);
                    }
                }
            }

            if let Some(ref monitor) = active_monitor {
                match monitor.capture_image() {
                    Ok(rgba_img) => {
                        let raw_w = rgba_img.width();
                        let raw_h = rgba_img.height();

                        if let (Ok(lw), Ok(lh)) = (monitor.width(), monitor.height()) {
                            cap_w.store(lw as i32, Ordering::Relaxed);
                            cap_h.store(lh as i32, Ordering::Relaxed);
                        }

                        let dyn_img = image::DynamicImage::ImageRgba8(rgba_img);
                        let scaled_img = if raw_w > 1920 {
                            let target_h =
                                ((raw_h as f32) * (1920.0 / raw_w as f32)).round() as u32;
                            dyn_img.resize_exact(
                                1920,
                                target_h,
                                image::imageops::FilterType::Triangle,
                            )
                        } else {
                            dyn_img
                        };

                        let width = scaled_img.width();
                        let height = scaled_img.height();
                        let rgb_img = scaled_img.to_rgb8();

                        let mut jpeg_data = Vec::new();
                        let mut encoder = JpegEncoder::new_with_quality(&mut jpeg_data, 75);
                        encoder.encode(&rgb_img, width, height, image::ExtendedColorType::Rgb8)?;

                        let frame = VideoFrame {
                            width,
                            height,
                            jpeg_data,
                        };
                        let encoded = bincode::serialize(&frame)?;
                        let len = (encoded.len() as u32).to_be_bytes();

                        if rt.block_on(send.write_all(&len)).is_err()
                            || rt.block_on(send.write_all(&encoded)).is_err()
                        {
                            break;
                        }
                    }
                    Err(_) => {
                        active_monitor = None;
                        std::thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                }
            } else {
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }

            let elapsed = start.elapsed();
            if elapsed < Duration::from_millis(33) {
                std::thread::sleep(Duration::from_millis(33) - elapsed);
            }
        }
        Ok(())
    });

    let _ = tokio::join!(input_task, capture_task);
    println!("🖥️ Escritorio remoto finalizado");
    Ok(())
}

fn execute_os_shortcut(enigo: &mut Enigo, sc: RemoteShortcut) {
    #[cfg(target_os = "macos")]
    let primary_mod = Key::Meta;
    #[cfg(not(target_os = "macos"))]
    let primary_mod = Key::Control;

    let target_key = match sc {
        RemoteShortcut::Copy => Key::Unicode('c'),
        RemoteShortcut::Paste => Key::Unicode('v'),
        RemoteShortcut::Cut => Key::Unicode('x'),
        RemoteShortcut::SelectAll => Key::Unicode('a'),
        RemoteShortcut::Undo => Key::Unicode('z'),
        RemoteShortcut::SwitchApp => Key::Tab,
        RemoteShortcut::SpotlightOrStart => Key::Space,
        RemoteShortcut::CloseWindow => Key::Unicode('w'),
    };

    let _ = enigo.key(primary_mod, Direction::Press);
    let _ = enigo.key(target_key, Direction::Click);
    let _ = enigo.key(primary_mod, Direction::Release);
}

async fn handle_uni_stream(mut recv: RecvStream) -> Result<()> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;

    let mut header_buf = vec![0u8; len];
    recv.read_exact(&mut header_buf).await?;
    let req: StreamRequest = bincode::deserialize(&header_buf)?;

    match req {
        StreamRequest::VirtualMicrophone => inject_virtual_microphone(recv).await?,
        StreamRequest::VirtualCamera => inject_virtual_camera(recv).await?,
        _ => {}
    }
    Ok(())
}

async fn inject_virtual_microphone(mut recv: RecvStream) -> Result<()> {
    println!("🎙️ Passthrough de micrófono virtual iniciado");
    let audio_buffer = Arc::new(Mutex::new(VecDeque::<f32>::with_capacity(48000)));
    let consumer_buf = audio_buffer.clone();

    std::thread::spawn(move || {
        let host = cpal::default_host();
        let device = host
            .output_devices()
            .ok()
            .and_then(|mut devs| {
                devs.find(|d| {
                    let name = d.name().unwrap_or_default().to_lowercase();
                    name.contains("cable") || name.contains("blackhole") || name.contains("virtual")
                })
            })
            .or_else(|| host.default_output_device())
            .expect("No se encontró dispositivo de salida de audio");

        println!("🔊 Reproduciendo audio hacia: {:?}", device.name());

        let config = cpal::StreamConfig {
            channels: 1,
            sample_rate: cpal::SampleRate(48000),
            buffer_size: cpal::BufferSize::Default,
        };

        let stream = device
            .build_output_stream(
                &config,
                move |output: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    let mut buf = consumer_buf.lock().unwrap();
                    for sample in output.iter_mut() {
                        *sample = buf.pop_front().unwrap_or(0.0);
                    }
                },
                |err| eprintln!("Error audio virtual: {}", err),
                None,
            )
            .unwrap();

        stream.play().unwrap();
        std::thread::park();
    });

    loop {
        let mut len_buf = [0u8; 4];
        if recv.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut buf = vec![0u8; len];
        if recv.read_exact(&mut buf).await.is_err() {
            break;
        }

        if let Ok(pkt) = bincode::deserialize::<AudioPacket>(&buf) {
            if let Ok(mut q) = audio_buffer.lock() {
                if q.len() > 24000 {
                    q.clear();
                }
                q.extend(pkt.samples);
            }
        }
    }
    Ok(())
}

async fn inject_virtual_camera(mut recv: RecvStream) -> Result<()> {
    println!("📷 Passthrough de cámara virtual iniciado");

    #[cfg(target_os = "linux")]
    let mut v4l2_file = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/video10")
        .ok();

    loop {
        let mut len_buf = [0u8; 4];
        if recv.read_exact(&mut len_buf).await.is_err() {
            break;
        }
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut buf = vec![0u8; len];
        if recv.read_exact(&mut buf).await.is_err() {
            break;
        }

        if let Ok(pkt) = bincode::deserialize::<CameraPacket>(&buf) {
            #[cfg(target_os = "linux")]
            if let Some(ref mut file) = v4l2_file {
                use std::io::Write;
                let _ = file.write_all(&pkt.rgb_data);
            }

            #[cfg(not(target_os = "linux"))]
            {
                let _ = pkt.rgb_data.len();
            }
        }
    }
    Ok(())
}

async fn start_local_webdav(root_dir: PathBuf) -> Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let dav_server = DavHandler::builder()
        .filesystem(LocalFs::new(
            root_dir,
            true,
            true,
            cfg!(target_os = "macos"),
        ))
        .locksystem(FakeLs::new())
        .autoindex(true)
        .build_handler();

    tokio::spawn(async move {
        loop {
            if let Ok((stream, _)) = listener.accept().await {
                let io = TokioIo::new(stream);
                let dav = dav_server.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let dav = dav.clone();
                        async move {
                            let resp = dav.handle(req).await;
                            let (mut parts, body) = resp.into_parts();
                            let full_bytes = match body.collect().await {
                                Ok(collected) => collected.to_bytes(),
                                Err(_) => Bytes::new(),
                            };

                            parts.headers.remove(hyper::header::TRANSFER_ENCODING);
                            parts.headers.insert(
                                hyper::header::CONTENT_LENGTH,
                                hyper::header::HeaderValue::from(full_bytes.len()),
                            );

                            Ok::<_, Infallible>(Response::from_parts(
                                parts,
                                ExactBytesBody(Some(full_bytes)),
                            ))
                        }
                    });
                    let _ = Builder::new(TokioExecutor::new())
                        .serve_connection(io, service)
                        .await;
                });
            }
        }
    });

    Ok(addr)
}

fn map_mouse_btn(btn: MouseBtn) -> Button {
    match btn {
        MouseBtn::Left => Button::Left,
        MouseBtn::Right => Button::Right,
        MouseBtn::Middle => Button::Middle,
    }
}

fn map_enigo_special_key(key: SpecialKey) -> Key {
    match key {
        SpecialKey::Return => Key::Return,
        SpecialKey::Backspace => Key::Backspace,
        SpecialKey::Tab => Key::Tab,
        SpecialKey::Escape => Key::Escape,
        SpecialKey::Delete => Key::Delete,
        SpecialKey::Space => Key::Space,
        SpecialKey::Up => Key::UpArrow,
        SpecialKey::Down => Key::DownArrow,
        SpecialKey::Left => Key::LeftArrow,
        SpecialKey::Right => Key::RightArrow,
        SpecialKey::Home => Key::Home,
        SpecialKey::End => Key::End,
        SpecialKey::PageUp => Key::PageUp,
        SpecialKey::PageDown => Key::PageDown,
    }
}

fn configure_client() -> Result<ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(
        protocol::SERVER_CERT_DER.to_vec(),
    ))?;

    let mut client_config = ClientConfig::with_root_certificates(Arc::new(roots))?;
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(Duration::from_secs(5)));
    transport.max_concurrent_bidi_streams(512u32.into());
    client_config.transport_config(Arc::new(transport));

    Ok(client_config)
}

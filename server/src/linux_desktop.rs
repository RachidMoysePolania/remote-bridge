//! Integración con el escritorio Linux: instancia única, icono de bandeja (StatusNotifierItem) y
//! supervivencia al cierre de la terminal que lanzó el servidor.

use crate::state::APP_ICON_PNG;
use anyhow::{bail, Context as _, Result};
use ksni::blocking::TrayMethods;
use std::{
    fs::{self, File, TryLockError},
    io::{Read, Write},
    os::{
        fd::AsRawFd,
        unix::net::{UnixListener, UnixStream},
    },
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::mpsc::UnboundedSender;

/// Debe coincidir con el nombre del `.desktop` que crea `packaging/linux/install.sh`; así el
/// escritorio asocia la ventana con su lanzador e icono.
pub const APP_ID: &str = "remote-bridge-server";

const SHOW_REQUEST: &[u8] = b"show";
const SHOW_REPLY: &[u8] = b"ok";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopEvent {
    ShowWindow,
    Quit,
    TrayLost,
}

pub enum InstanceClaim {
    Primary(PrimaryInstance),
    AlreadyRunning,
}

/// Mantiene el bloqueo de instancia única mientras viva el proceso.
pub struct PrimaryInstance {
    lock: File,
    listener: UnixListener,
}

/// El bloqueo vive en la carpeta de datos porque es lo que dos servidores no pueden compartir
/// (token, certificado y ajustes), y no depende de que exista `XDG_RUNTIME_DIR`.
pub fn claim_instance(data_dir: &Path) -> Result<InstanceClaim> {
    fs::create_dir_all(data_dir)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join("instance.lock"))?;
    let socket_path = data_dir.join("instance.sock");

    match lock.try_lock() {
        Ok(()) => {
            // Con el bloqueo en mano, cualquier socket previo es de un proceso que ya terminó.
            let _ = fs::remove_file(&socket_path);
            let listener = UnixListener::bind(&socket_path)
                .with_context(|| format!("No se pudo crear {}", socket_path.display()))?;
            Ok(InstanceClaim::Primary(PrimaryInstance { lock, listener }))
        }
        Err(TryLockError::WouldBlock) => {
            ask_running_instance_to_show(&socket_path, Duration::from_secs(5))?;
            Ok(InstanceClaim::AlreadyRunning)
        }
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

fn ask_running_instance_to_show(socket_path: &Path, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if send_show_request(socket_path).unwrap_or(false) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("Remote Bridge Server ya está en ejecución, pero no responde");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn send_show_request(socket_path: &Path) -> std::io::Result<bool> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    stream.write_all(SHOW_REQUEST)?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut reply = Vec::new();
    stream.take(16).read_to_end(&mut reply)?;
    Ok(reply == SHOW_REPLY)
}

impl PrimaryInstance {
    pub fn listen(self, events: UnboundedSender<DesktopEvent>) {
        std::thread::spawn(move || {
            // El cierre solo captura los campos que usa: sin esto se soltaría el bloqueo aquí mismo.
            let _lock = self.lock;
            for mut stream in self.listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut request = Vec::new();
                if (&stream).take(16).read_to_end(&mut request).is_ok()
                    && request == SHOW_REQUEST
                    && events.send(DesktopEvent::ShowWindow).is_ok()
                {
                    let _ = stream.write_all(SHOW_REPLY);
                }
            }
        });
    }
}

/// Cerrar la terminal envía SIGHUP, cuya acción por defecto es terminar el proceso.
pub fn survive_terminal_close(tokio_handle: &tokio::runtime::Handle) {
    tokio_handle.spawn(async {
        use tokio::signal::unix::{signal, SignalKind};
        let Ok(mut hangup) = signal(SignalKind::hangup()) else {
            return;
        };
        while hangup.recv().await.is_some() {
            detach_stdio();
        }
    });
}

/// `eprintln!` entra en pánico si la terminal ya no existe (EIO).
fn detach_stdio() {
    if let Ok(null) = File::options().read(true).write(true).open("/dev/null") {
        for fd in 0..=2 {
            // SAFETY: `null` sigue abierto durante la llamada y 0..=2 son los descriptores estándar.
            unsafe { libc::dup2(null.as_raw_fd(), fd) };
        }
    }
}

/// Al abrirse desde el menú no hay terminal donde leer un error que impide mostrar la ventana.
pub fn notify_failure(error: &anyhow::Error) {
    eprintln!("Remote Bridge Server: {error:#}");
    let hints = std::collections::HashMap::<&str, zbus::zvariant::Value>::new();
    let _ = zbus::blocking::Connection::session().and_then(|bus| {
        bus.call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "Remote Bridge Server",
                0u32,
                APP_ID,
                "Remote Bridge Server no pudo abrirse",
                format!("{error:#}"),
                Vec::<&str>::new(),
                hints,
                -1i32,
            ),
        )
    });
}

struct ServerTray {
    events: UnboundedSender<DesktopEvent>,
    icons: Vec<ksni::Icon>,
}

impl ksni::Tray for ServerTray {
    fn id(&self) -> String {
        APP_ID.into()
    }

    fn title(&self) -> String {
        "Remote Bridge Server".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icons.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Remote Bridge Server".into(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.events.send(DesktopEvent::ShowWindow);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{MenuItem, StandardItem};
        vec![
            StandardItem {
                label: "Abrir Remote Bridge".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.events.send(DesktopEvent::ShowWindow);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Salir del Servidor".into(),
                activate: Box::new(|tray: &mut Self| {
                    let _ = tray.events.send(DesktopEvent::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        let _ = self.events.send(DesktopEvent::TrayLost);
        true
    }
}

/// Icono de bandeja en marcha. Vacío mientras arranca o si no hay bus de sesión.
#[derive(Clone, Default)]
pub struct TrayIcon {
    bus: Arc<OnceLock<zbus::blocking::Connection>>,
}

impl TrayIcon {
    pub fn spawn(&self, events: UnboundedSender<DesktopEvent>) {
        let bus = self.bus.clone();
        std::thread::spawn(move || {
            let tray = ServerTray {
                events,
                icons: tray_icons(),
            };
            if tray.assume_sni_available(true).spawn().is_ok() {
                if let Ok(connection) = zbus::blocking::Connection::session() {
                    let _ = bus.set(connection);
                }
            }
        });
    }

    /// Se consulta al bus en cada uso: los avisos de ksni pueden perder un relevo entre paneles.
    pub fn is_visible(&self) -> bool {
        self.bus.get().is_some_and(|bus| {
            zbus::blocking::fdo::DBusProxy::new(bus)
                .and_then(|dbus| {
                    let watcher = "org.kde.StatusNotifierWatcher".try_into()?;
                    Ok(dbus.name_has_owner(watcher)?)
                })
                .unwrap_or(false)
        })
    }
}

fn tray_icons() -> Vec<ksni::Icon> {
    let Ok(source) = image::load_from_memory_with_format(APP_ICON_PNG, image::ImageFormat::Png)
    else {
        return Vec::new();
    };
    [22u32, 32, 64]
        .into_iter()
        .map(|side| {
            let mut data = source
                .resize_exact(side, side, image::imageops::FilterType::Lanczos3)
                .to_rgba8()
                .into_raw();
            for pixel in data.chunks_exact_mut(4) {
                pixel.rotate_right(1); // RGBA -> ARGB
            }
            ksni::Icon {
                width: side as i32,
                height: side as i32,
                data,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn second_launch_shows_the_running_instance() {
        let dir = tempfile::tempdir().unwrap();
        let InstanceClaim::Primary(first) = claim_instance(dir.path()).unwrap() else {
            panic!("the first launch must own the instance");
        };
        let (tx, mut rx) = unbounded_channel();
        first.listen(tx);

        assert!(matches!(
            claim_instance(dir.path()).unwrap(),
            InstanceClaim::AlreadyRunning
        ));
        assert_eq!(rx.try_recv(), Ok(DesktopEvent::ShowWindow));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn stale_socket_does_not_block_the_next_launch() {
        let dir = tempfile::tempdir().unwrap();
        drop(claim_instance(dir.path()).unwrap());
        assert!(dir.path().join("instance.sock").exists());
        assert!(matches!(
            claim_instance(dir.path()).unwrap(),
            InstanceClaim::Primary(_)
        ));
    }

    #[test]
    fn unresponsive_instance_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("instance.sock");
        assert!(ask_running_instance_to_show(&missing, Duration::from_millis(50)).is_err());
    }

    #[test]
    fn tray_icons_are_argb() {
        let icons = tray_icons();
        assert_eq!(icons.len(), 3);
        for icon in icons {
            assert_eq!(icon.data.len() as i32, icon.width * icon.height * 4);
            let center = ((icon.height / 2 * icon.width + icon.width / 2) * 4) as usize;
            assert_eq!(icon.data[center], 255, "the icon centre is opaque");
        }
    }
}

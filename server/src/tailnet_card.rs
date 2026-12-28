use crate::{dashboard::DashboardView, os::mono_font_name};
use gpui::{div, prelude::*, px, rgb, Context, Div};
use std::{
    net::{IpAddr, Ipv4Addr, UdpSocket},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tailnet::Status;

const REFRESH: Duration = Duration::from_secs(10);

#[derive(Clone, PartialEq, Eq)]
struct Addresses {
    tailscale: Status,
    lan: Option<Ipv4Addr>,
}

/// Keeps this computer's addresses up to date while the dashboard is open.
pub struct AddressWatch {
    latest: Arc<Mutex<Option<Addresses>>>,
}

impl AddressWatch {
    pub fn start(runtime: &tokio::runtime::Handle, ui_dirty: Arc<AtomicBool>) -> Self {
        let latest = Arc::new(Mutex::new(None));
        let watched = Arc::downgrade(&latest);
        runtime.spawn(async move {
            loop {
                let Ok(now) = tokio::task::spawn_blocking(|| Addresses {
                    tailscale: tailnet::snapshot().status,
                    lan: lan_ipv4(),
                })
                .await
                else {
                    break;
                };
                let Some(latest) = watched.upgrade() else {
                    break;
                };
                if let Ok(mut current) = latest.lock() {
                    if current.as_ref() != Some(&now) {
                        *current = Some(now);
                        ui_dirty.store(true, Ordering::Release);
                    }
                }
                drop(latest);
                tokio::time::sleep(REFRESH).await;
            }
        });
        Self { latest }
    }
}

/// The address of the default route. Connecting a UDP socket sends nothing.
fn lan_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:53").ok()?;
    match socket.local_addr().ok()?.ip() {
        // With a Tailscale exit node the default route is not the LAN.
        IpAddr::V4(ip) if ip.is_private() => Some(ip),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Row {
    label: &'static str,
    /// Also identifies the row for the "copied" mark.
    tag: &'static str,
    address: String,
}

/// The addresses to offer, best one first, and a sentence on what they are good for.
fn describe(addresses: Option<&Addresses>, port: u16) -> (Vec<Row>, &'static str) {
    let Some(Addresses { tailscale, lan }) = addresses else {
        return (Vec::new(), "Comprobando Tailscale...");
    };
    let mut rows = Vec::new();
    let hint = match tailscale {
        Status::Running { ipv4, dns_name } => {
            rows.push(Row {
                label: "Tailscale",
                tag: "addr-tailscale",
                address: format!("{ipv4}:{port}"),
            });
            rows.extend(dns_name.as_ref().map(|name| Row {
                label: "Nombre",
                tag: "addr-magicdns",
                address: format!("{name}:{port}"),
            }));
            "Usa la dirección de Tailscale desde cualquier red."
        }
        Status::NotInstalled => {
            "Tailscale no está instalado: solo se puede conectar desde esta red o por URL pública."
        }
        Status::Off => {
            "Tailscale está apagado. Ábrelo y conéctalo para usarlo desde cualquier red."
        }
        Status::NeedsLogin => {
            "Falta iniciar sesión en Tailscale, o que un administrador apruebe este equipo."
        }
    };
    rows.extend(lan.map(|ip| Row {
        label: "LAN",
        tag: "addr-lan",
        address: format!("{ip}:{port}"),
    }));
    (rows, hint)
}

pub fn render(
    watch: &AddressWatch,
    port: u16,
    copied: Option<&'static str>,
    cx: &mut Context<DashboardView>,
) -> Div {
    let addresses = watch.latest.lock().ok().and_then(|a| a.clone());
    let running = matches!(
        addresses,
        Some(Addresses {
            tailscale: Status::Running { .. },
            ..
        })
    );
    let (rows, hint) = describe(addresses.as_ref(), port);

    div()
        .px_3()
        .py_2p5()
        .border_b_1()
        .border_color(rgb(0x27272a))
        .bg(rgb(0x0d1016))
        .flex()
        .flex_col()
        .gap_1p5()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(7.0))
                        .h(px(7.0))
                        .rounded_full()
                        .bg(rgb(if running { 0x22c55e } else { 0xeab308 })),
                )
                .child(
                    div()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(0x93c5fd))
                        .child("DIRECCIÓN DE ESTE SERVIDOR"),
                ),
        )
        .children(rows.into_iter().enumerate().map(|(i, row)| {
            let is_copied = copied == Some(row.tag);
            let (tag, address) = (row.tag, row.address.clone());
            div()
                .w_full()
                .min_w(px(0.0))
                .flex()
                .items_center()
                .gap_1p5()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(0x18181b))
                .border_1()
                .border_color(rgb(if i == 0 { 0x1d4ed8 } else { 0x27272a }))
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(58.0))
                        .text_xs()
                        .text_color(rgb(0xa1a1aa))
                        .child(row.label),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .font_family(mono_font_name())
                        .text_xs()
                        .text_color(rgb(if i == 0 { 0x38bdf8 } else { 0xd4d4d8 }))
                        .child(row.address),
                )
                .child(
                    div()
                        .id(row.tag)
                        .flex_shrink_0()
                        .whitespace_nowrap()
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .bg(rgb(if is_copied { 0x16a34a } else { 0x27272a }))
                        .hover(|s| s.bg(rgb(0x3f3f46)))
                        .cursor_pointer()
                        .text_xs()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(0xffffff))
                        .on_click(cx.listener(move |view, _, _, cx| {
                            view.copy_text(tag, address.clone(), cx);
                        }))
                        .child(if is_copied { "OK" } else { "Copiar" }),
                )
        }))
        .child(div().text_xs().text_color(rgb(0xa1a1aa)).child(hint))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(tailscale: Status) -> Vec<String> {
        let addresses = Addresses {
            tailscale,
            lan: Some(Ipv4Addr::new(192, 168, 1, 50)),
        };
        let (rows, hint) = describe(Some(&addresses), 4433);
        assert!(!hint.is_empty());
        rows.into_iter().map(|r| r.address).collect()
    }

    #[test]
    fn tailscale_address_comes_first_and_lan_is_always_offered() {
        let running = Status::Running {
            ipv4: Ipv4Addr::new(100, 101, 102, 103),
            dns_name: Some("pc.tail1234.ts.net".to_string()),
        };
        assert_eq!(
            offered(running),
            [
                "100.101.102.103:4433",
                "pc.tail1234.ts.net:4433",
                "192.168.1.50:4433"
            ]
        );
        for status in [Status::NotInstalled, Status::Off, Status::NeedsLogin] {
            assert_eq!(offered(status), ["192.168.1.50:4433"]);
        }
        assert!(describe(None, 4433).0.is_empty());
    }
}

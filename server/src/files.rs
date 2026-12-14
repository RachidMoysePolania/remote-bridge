use crate::{
    net::{
        copy_file_between_clients, download_file_over_quic, list_remote_files,
        upload_files_to_dir_over_quic,
    },
    os::{mono_font_name, system_font_name},
    state::{format_bytes, ActivityLog, ClientRegistry},
};
use gpui::{
    div, prelude::*, px, rgb, Context, IntoElement, PathPromptOptions, Render, SharedString, Window,
};
use protocol::{ClientInfo, FileEntry, FileListResponse};
use quinn::Connection;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

struct FilesState {
    rel_path: String,
    entries: Vec<FileEntry>,
    loading: bool,
    status: String,
}

/// Ventana dedicada para explorar carpetas remotas y transferir archivos por QUIC directo (sin límite de 50 MB)
pub struct RemoteFilesWindow {
    client_id: Uuid,
    hostname: String,
    os: String,
    conn: Connection,
    registry: ClientRegistry,
    selected_peer: Option<Uuid>,
    tokio_handle: tokio::runtime::Handle,
    activity: ActivityLog,
    state: Arc<Mutex<FilesState>>,
    async_status: Arc<Mutex<Option<String>>>,
}

impl RemoteFilesWindow {
    pub fn new(
        info: ClientInfo,
        conn: Connection,
        registry: ClientRegistry,
        tokio_handle: tokio::runtime::Handle,
        activity: ActivityLog,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = Arc::new(Mutex::new(FilesState {
            rel_path: String::new(),
            entries: Vec::new(),
            loading: true,
            status: "Cargando carpeta compartida...".to_string(),
        }));
        let async_status: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        let status_reader = async_status.clone();
        let state_poll = state.clone();
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let keep_alive = this.update(cx, |_view, cx| {
                let mut changed = false;
                if let Ok(mut guard) = status_reader.lock() {
                    if let Some(msg) = guard.take() {
                        if let Ok(mut st) = state_poll.lock() {
                            st.status = msg;
                        }
                        changed = true;
                    }
                }
                if changed {
                    cx.notify();
                }
            });
            if keep_alive.is_err() {
                break;
            }
        })
        .detach();

        let selected_peer = registry
            .iter()
            .find(|e| *e.key() != info.id)
            .map(|e| *e.key());

        let view = Self {
            client_id: info.id,
            hostname: info.hostname,
            os: info.os,
            conn,
            registry,
            selected_peer,
            tokio_handle,
            activity,
            state,
            async_status,
        };
        view.load_dir(String::new(), cx);
        view
    }

    fn load_dir(&self, rel_path: String, cx: &mut Context<Self>) {
        if let Ok(mut st) = self.state.lock() {
            st.loading = true;
            st.status = format!("Leyendo /{}...", rel_path);
        }
        cx.notify();

        let conn = self.conn.clone();
        let state_ref = self.state.clone();
        let tokio_handle = self.tokio_handle.clone();

        cx.spawn(async move |this, cx| {
            let res = tokio_handle
                .spawn(async move { list_remote_files(&conn, rel_path).await })
                .await;

            if let Ok(mut st) = state_ref.lock() {
                st.loading = false;
                match res {
                    Ok(Ok(FileListResponse::Ok { rel_path, entries })) => {
                        let count = entries.len();
                        st.rel_path = rel_path;
                        st.entries = entries;
                        st.status = format!("{} elemento(s) — listo para descarga/subida directa QUIC", count);
                    }
                    Ok(Ok(FileListResponse::Err(msg))) => {
                        st.status = msg;
                    }
                    Ok(Err(e)) => {
                        st.status = format!("Error de conexión: {}", e);
                    }
                    Err(e) => {
                        st.status = format!("Error interno: {}", e);
                    }
                }
            }
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
    }

    fn go_up(&self, cx: &mut Context<Self>) {
        let cur = self
            .state
            .lock()
            .map(|s| s.rel_path.clone())
            .unwrap_or_default();
        if cur.is_empty() {
            return;
        }
        let parent = match cur.rsplit_once('/') {
            Some((p, _)) => p.to_string(),
            None => String::new(),
        };
        self.load_dir(parent, cx);
    }

    fn upload_here(&self, cx: &mut Context<Self>) {
        let cur = self
            .state
            .lock()
            .map(|s| s.rel_path.clone())
            .unwrap_or_default();
        let conn = self.conn.clone();
        let tokio_handle = self.tokio_handle.clone();
        let status_out = self.async_status.clone();
        let activity = self.activity.clone();
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(format!("Subir archivos a /{}", cur).into()),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            let dir_for_reload = cur.clone();
            let _ = tokio_handle
                .spawn(async move {
                    upload_files_to_dir_over_quic(conn, cur, paths, status_out, activity).await;
                })
                .await;
            let _ = this.update(cx, |view, cx| {
                view.load_dir(dir_for_reload, cx);
            });
        })
        .detach();
    }

    fn download_entry(&self, filename: String, cx: &mut Context<Self>) {
        let cur = self
            .state
            .lock()
            .map(|s| s.rel_path.clone())
            .unwrap_or_default();
        let rel_file = if cur.is_empty() {
            filename.clone()
        } else {
            format!("{}/{}", cur, filename)
        };

        let default_dir = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(|p| PathBuf::from(p).join("Downloads"))
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from("."));

        let save_rx = cx.prompt_for_new_path(&default_dir, Some(&filename));
        let conn = self.conn.clone();
        let tokio_handle = self.tokio_handle.clone();
        let status_out = self.async_status.clone();
        let activity = self.activity.clone();

        cx.spawn(async move |_this, _cx| {
            let Ok(Ok(Some(dest_path))) = save_rx.await else {
                return;
            };
            tokio_handle.spawn(async move {
                if let Err(e) =
                    download_file_over_quic(conn, rel_file, dest_path, status_out.clone(), activity)
                        .await
                {
                    if let Ok(mut st) = status_out.lock() {
                        *st = Some(format!("Error descargando {}: {}", filename, e));
                    }
                }
            });
        })
        .detach();
    }

    fn copy_entry_to_peer(&self, filename: String, dest_id: Uuid, cx: &mut Context<Self>) {
        let Some((dest_conn, dest_host)) = self
            .registry
            .get(&dest_id)
            .map(|e| (e.conn.clone(), e.info.hostname.clone()))
        else {
            if let Ok(mut st) = self.state.lock() {
                st.status = "El dispositivo destino ya no está conectado.".to_string();
            }
            cx.notify();
            return;
        };

        let cur = self
            .state
            .lock()
            .map(|s| s.rel_path.clone())
            .unwrap_or_default();
        let rel_file = if cur.is_empty() {
            filename.clone()
        } else {
            format!("{}/{}", cur, filename)
        };

        let src_conn = self.conn.clone();
        let src_host = self.hostname.clone();
        let status_out = self.async_status.clone();
        let activity = self.activity.clone();

        if let Ok(mut st) = self.state.lock() {
            st.status = format!("Iniciando copia {} → {}...", filename, dest_host);
        }
        cx.notify();

        self.tokio_handle.spawn(async move {
            if let Err(e) = copy_file_between_clients(
                src_conn,
                src_host,
                rel_file,
                dest_conn,
                dest_host.clone(),
                String::new(),
                status_out.clone(),
                activity,
            )
            .await
            {
                if let Ok(mut st) = status_out.lock() {
                    *st = Some(format!("Error copiando a {}: {}", dest_host, e));
                }
            }
        });
    }
}

impl Render for RemoteFilesWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut peers: Vec<(Uuid, String)> = self
            .registry
            .iter()
            .filter(|e| *e.key() != self.client_id)
            .map(|e| (*e.key(), e.info.hostname.clone()))
            .collect();
        peers.sort_by(|a, b| a.1.cmp(&b.1));

        if let Some(sel) = self.selected_peer {
            if !peers.iter().any(|(id, _)| *id == sel) {
                self.selected_peer = peers.first().map(|(id, _)| *id);
            }
        } else {
            self.selected_peer = peers.first().map(|(id, _)| *id);
        }
        let target_peer = self.selected_peer.and_then(|id| {
            peers
                .iter()
                .find(|(pid, _)| *pid == id)
                .map(|(pid, name)| (*pid, name.clone()))
        });
        let (rel_path, entries, loading, status) = self
            .state
            .lock()
            .map(|s| (s.rel_path.clone(), s.entries.clone(), s.loading, s.status.clone()))
            .unwrap_or_else(|_| (String::new(), Vec::new(), false, String::new()));

        let display_path = if rel_path.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", rel_path)
        };
        let rel_for_refresh = rel_path.clone();

        div()
            .size_full()
            .font_family(system_font_name())
            .bg(rgb(0x09090b))
            .text_color(rgb(0xe4e4e7))
            .flex()
            .flex_col()
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_3()
                    .bg(rgb(0x141418))
                    .border_b_1()
                    .border_color(rgb(0x27272a))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_color(rgb(0xffffff))
                                    .child(format!(
                                        "Explorador QUIC — {} ({})",
                                        self.hostname,
                                        self.os.to_uppercase()
                                    )),
                            )
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .max_w(px(300.0))
                                    .truncate()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(rgb(0x18181b))
                                    .font_family(mono_font_name())
                                    .text_xs()
                                    .text_color(rgb(0x38bdf8))
                                    .child(display_path),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("files-btn-up")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.go_up(cx);
                                    }))
                                    .child("↑ Subir"),
                            )
                            .child(
                                div()
                                    .id("files-btn-refresh")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x27272a))
                                    .hover(|s| s.bg(rgb(0x3f3f46)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .on_click(cx.listener(move |view, _, _, cx| {
                                        view.load_dir(rel_for_refresh.clone(), cx);
                                    }))
                                    .child("Actualizar"),
                            )
                            .child(
                                div()
                                    .id("files-btn-upload")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_md()
                                    .bg(rgb(0x4f46e5))
                                    .hover(|s| s.bg(rgb(0x4338ca)))
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .on_click(cx.listener(|view, _, _, cx| {
                                        view.upload_here(cx);
                                    }))
                                    .child("Subir Aquí"),
                            ),
                    ),
            )
            .when(!peers.is_empty(), |this| {
                let selected_id = self.selected_peer;
                this.child(
                    div()
                        .w_full()
                        .px_4()
                        .py_2()
                        .bg(rgb(0x111116))
                        .border_b_1()
                        .border_color(rgb(0x27272a))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(rgb(0xa1a1aa))
                                .child("Copiar directo a otro dispositivo:"),
                        )
                        .children(peers.into_iter().map(|(pid, pname)| {
                            let active = selected_id == Some(pid);
                            div()
                                .id(SharedString::from(format!("peer-dst-{}", pid)))
                                .px_2()
                                .py_0p5()
                                .rounded_md()
                                .bg(if active { rgb(0x0284c7) } else { rgb(0x27272a) })
                                .hover(|s| s.bg(if active { rgb(0x0369a1) } else { rgb(0x3f3f46) }))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(0xffffff))
                                .on_click(cx.listener(move |view, _, _, cx| {
                                    view.selected_peer = Some(pid);
                                    cx.notify();
                                }))
                                .child(pname)
                        })),
                )
            })
            .child(
                div()
                    .id("files-list-scroll")
                    .flex_1()
                    .w_full()
                    .min_w(px(0.0))
                    .overflow_y_scroll()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when(loading, |this| {
                        this.child(
                            div()
                                .p_4()
                                .text_xs()
                                .text_color(rgb(0xa1a1aa))
                                .child("Cargando contenido de la carpeta..."),
                        )
                    })
                    .when(!loading && entries.is_empty(), |this| {
                        this.child(
                            div()
                                .p_4()
                                .text_xs()
                                .text_color(rgb(0x71717a))
                                .child("Carpeta vacía."),
                        )
                    })
                    .children(entries.into_iter().enumerate().map(|(idx, entry)| {
                        let name = entry.name.clone();
                        let is_dir = entry.is_dir;
                        let next_path = if rel_path.is_empty() {
                            name.clone()
                        } else {
                            format!("{}/{}", rel_path, name)
                        };

                        div()
                            .id(SharedString::from(format!("file-row-{}", idx)))
                            .w_full()
                            .min_w(px(0.0))
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(rgb(0x141418))
                            .border_1()
                            .border_color(rgb(0x27272a))
                            .hover(|s| s.border_color(rgb(0x3f3f46)))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(if is_dir {
                                                rgb(0x0f2942)
                                            } else {
                                                rgb(0x27272a)
                                            })
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(if is_dir {
                                                rgb(0x38bdf8)
                                            } else {
                                                rgb(0xa1a1aa)
                                            })
                                            .when_some(
                                        if !is_dir { target_peer.clone() } else { None },
                                        |this, (dst_id, dst_name)| {
                                            let fname = name.clone();
                                            this.child(
                                                div()
                                                    .id(SharedString::from(format!("cp-peer-{}", idx)))
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded_md()
                                                    .bg(rgb(0x0284c7))
                                                    .hover(|s| s.bg(rgb(0x0369a1)))
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xffffff))
                                                    .on_click(cx.listener(move |view, _, _, cx| {
                                                        view.copy_entry_to_peer(
                                                            fname.clone(),
                                                            dst_id,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(format!("Copiar → {}", dst_name)),
                                            )
                                        },
                                    )
                                    .child(if is_dir { "DIR" } else { "FILE" }),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .truncate()
                                            .font_family(mono_font_name())
                                            .text_xs()
                                            .text_color(rgb(0xf4f4f5))
                                            .child(name.clone()),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(!is_dir, |this| {
                                        this.child(
                                            div()
                                                .whitespace_nowrap()
                                                .text_xs()
                                                .text_color(rgb(0x71717a))
                                                .child(format_bytes(entry.size)),
                                        )
                                    })
                                    .when_some(
                                        if !is_dir { target_peer.clone() } else { None },
                                        |this, (dst_id, dst_name)| {
                                            let fname = name.clone();
                                            this.child(
                                                div()
                                                    .id(SharedString::from(format!("cp-peer-{}", idx)))
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded_md()
                                                    .bg(rgb(0x0284c7))
                                                    .hover(|s| s.bg(rgb(0x0369a1)))
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xffffff))
                                                    .on_click(cx.listener(move |view, _, _, cx| {
                                                        view.copy_entry_to_peer(
                                                            fname.clone(),
                                                            dst_id,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(format!("Copiar → {}", dst_name)),
                                            )
                                        },
                                    )
                                    .child(if is_dir {
                                        div()
                                            .id(SharedString::from(format!("open-dir-{}", idx)))
                                            .px_2p5()
                                            .py_1()
                                            .rounded_md()
                                            .bg(rgb(0x0284c7))
                                            .hover(|s| s.bg(rgb(0x0369a1)))
                                            .cursor_pointer()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xffffff))
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.load_dir(next_path.clone(), cx);
                                            }))
                                            .child("Abrir")
                                    } else {
                                        div()
                                            .id(SharedString::from(format!("dl-file-{}", idx)))
                                            .px_2p5()
                                            .py_1()
                                            .rounded_md()
                                            .bg(rgb(0x16a34a))
                                            .hover(|s| s.bg(rgb(0x15803d)))
                                            .cursor_pointer()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xffffff))
                                            .on_click(cx.listener(move |view, _, _, cx| {
                                                view.download_entry(name.clone(), cx);
                                            }))
                                            .child("Descargar QUIC")
                                    }),
                            )
                    })),
            )
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_1p5()
                    .bg(rgb(0x111114))
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .text_xs()
                    .text_color(rgb(0xa1a1aa))
                    .truncate()
                    .child(status),
            )
    }
}

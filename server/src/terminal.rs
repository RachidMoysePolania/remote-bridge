use crate::{
    net::send_stream_header,
    os::{mono_font_name, system_font_name},
    state::{MAX_TERMINAL_LINES, MAX_TERMINAL_MSG_BYTES},
};
use gpui::{
    div, prelude::*, px, rgb, AnyElement, App, ClipboardItem, Context, FocusHandle, Focusable,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, Render, ScrollHandle, SharedString,
    Window,
};
use protocol::{ClientInfo, StreamRequest, TerminalInput, TerminalOutput};
use quinn::Connection;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::{
    mpsc::{self, Sender},
    watch,
};

#[derive(Clone)]
pub struct AnsiSpan {
    pub text: String,
    pub color: u32,
    pub bold: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TermLineKind {
    System,
    Command,
    Stdout,
    Stderr,
}

#[derive(Clone)]
pub struct TermLine {
    pub plain: String,
    pub spans: Vec<AnsiSpan>,
}

fn ansi_sgr_color(code: u32) -> Option<u32> {
    match code {
        30 => Some(0x52525b),
        31 => Some(0xf87171),
        32 => Some(0x4ade80),
        33 => Some(0xfacc15),
        34 => Some(0x60a5fa),
        35 => Some(0xc084fc),
        36 => Some(0x22d3ee),
        37 => Some(0xe4e4e7),
        90 => Some(0x71717a),
        91 => Some(0xfca5a5),
        92 => Some(0x86efac),
        93 => Some(0xfde047),
        94 => Some(0x93c5fd),
        95 => Some(0xd8b4fe),
        96 => Some(0x67e8f9),
        97 => Some(0xffffff),
        _ => None,
    }
}

/// Parsea una línea con códigos ANSI SGR a segmentos con color/negrita y texto plano limpio
pub fn parse_ansi_line(raw: &str, default_color: u32) -> (String, Vec<AnsiSpan>) {
    let mut plain = String::with_capacity(raw.len());
    let mut spans: Vec<AnsiSpan> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_color = default_color;
    let mut cur_bold = false;

    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    let mut seq = String::new();
                    let mut final_ch = '\0';
                    for nc in chars.by_ref() {
                        if ('@'..='~').contains(&nc) {
                            final_ch = nc;
                            break;
                        }
                        seq.push(nc);
                    }
                    if final_ch == 'm' {
                        if !cur_text.is_empty() {
                            spans.push(AnsiSpan {
                                text: std::mem::take(&mut cur_text),
                                color: cur_color,
                                bold: cur_bold,
                            });
                        }
                        if seq.is_empty() {
                            cur_color = default_color;
                            cur_bold = false;
                        } else {
                            for part in seq.split(';') {
                                match part.parse::<u32>().unwrap_or(0) {
                                    0 => {
                                        cur_color = default_color;
                                        cur_bold = false;
                                    }
                                    1 => cur_bold = true,
                                    22 => cur_bold = false,
                                    39 => cur_color = default_color,
                                    code => {
                                        if let Some(rgb_val) = ansi_sgr_color(code) {
                                            cur_color = rgb_val;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(nc) = chars.next() {
                        if nc == '\x07' {
                            break;
                        }
                        if nc == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
        } else if c == '\r' || c == '\x07' {
            // Ignorar CR/BEL en render de líneas
        } else {
            plain.push(c);
            cur_text.push(c);
        }
    }

    if !cur_text.is_empty() {
        spans.push(AnsiSpan {
            text: cur_text,
            color: cur_color,
            bold: cur_bold,
        });
    }

    (plain, spans)
}

pub fn strip_ansi_codes(input: &str) -> String {
    parse_ansi_line(input, 0xe4e4e7).0
}

pub struct TerminalBuffer {
    pub lines: VecDeque<TermLine>,
    pending_stdout: String,
    pending_stderr: String,
    shell_info: String,
    cwd: String,
    connected: bool,
    exited: bool,
}

impl TerminalBuffer {
    pub fn new() -> Self {
        let mut lines = VecDeque::with_capacity(256);
        lines.push_back(TermLine {
            plain: "Conectando sesión PTY remota...".to_string(),
            spans: vec![AnsiSpan {
                text: "Conectando sesión PTY remota...".to_string(),
                color: 0x34d399,
                bold: false,
            }],
        });
        Self {
            lines,
            pending_stdout: String::new(),
            pending_stderr: String::new(),
            shell_info: "Conectando...".to_string(),
            cwd: String::new(),
            connected: false,
            exited: false,
        }
    }

    pub fn push_line(&mut self, kind: TermLineKind, raw: String) {
        if self.lines.len() >= MAX_TERMINAL_LINES {
            self.lines.pop_front();
        }
        let default_color = match kind {
            TermLineKind::System => 0x34d399,
            TermLineKind::Command => 0x38bdf8,
            TermLineKind::Stdout => 0xe4e4e7,
            TermLineKind::Stderr => 0xf87171,
        };
        let (plain, mut spans) = parse_ansi_line(&raw, default_color);
        if kind == TermLineKind::Command {
            for s in &mut spans {
                s.bold = true;
            }
        }
        self.lines.push_back(TermLine { plain, spans });
    }

    pub fn push_chunk(&mut self, kind: TermLineKind, raw: &str) {
        let partial = match kind {
            TermLineKind::Stderr => &mut self.pending_stderr,
            _ => &mut self.pending_stdout,
        };
        partial.push_str(raw);

        let mut completed = Vec::new();
        while let Some(idx) = partial.find('\n') {
            let line = partial[..idx].to_string();
            partial.drain(..=idx);
            completed.push(line);
        }
        if partial.len() > 8192 {
            let chunk = std::mem::take(partial);
            completed.push(chunk);
        }
        for line in completed {
            self.push_line(kind, line);
        }
    }

    pub fn flush_pending(&mut self) {
        if !self.pending_stdout.is_empty() {
            let text = std::mem::take(&mut self.pending_stdout);
            self.push_line(TermLineKind::Stdout, text);
        }
        if !self.pending_stderr.is_empty() {
            let text = std::mem::take(&mut self.pending_stderr);
            self.push_line(TermLineKind::Stderr, text);
        }
    }

    pub fn all_text(&self) -> String {
        let mut out = String::new();
        for l in &self.lines {
            out.push_str(&l.plain);
            out.push('\n');
        }
        if !self.pending_stdout.is_empty() {
            out.push_str(&strip_ansi_codes(&self.pending_stdout));
            out.push('\n');
        }
        if !self.pending_stderr.is_empty() {
            out.push_str(&strip_ansi_codes(&self.pending_stderr));
            out.push('\n');
        }
        out
    }
}

pub struct RemoteTerminalWindow {
    hostname: String,
    os: String,
    conn: Connection,
    tokio_handle: tokio::runtime::Handle,
    buffer: Arc<Mutex<TerminalBuffer>>,
    dirty: Arc<AtomicBool>,
    input_tx: Sender<TerminalInput>,
    shutdown_tx: watch::Sender<bool>,
    raw_pty_mode: bool,
    pty_cols: u16,
    pty_rows: u16,
    input_text: String,
    cursor_pos: usize,
    history: Vec<String>,
    history_idx: Option<usize>,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    status_hint: SharedString,
}

impl Drop for RemoteTerminalWindow {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Focusable for RemoteTerminalWindow {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn spawn_terminal_stream(
    tokio_handle: &tokio::runtime::Handle,
    conn: Connection,
    buffer: Arc<Mutex<TerminalBuffer>>,
    dirty: Arc<AtomicBool>,
) -> (Sender<TerminalInput>, watch::Sender<bool>) {
    let (input_tx, mut input_rx) = mpsc::channel::<TerminalInput>(128);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let task_shutdown_tx = shutdown_tx.clone();

    tokio_handle.spawn(async move {
        let stream_res = conn.open_bi().await;
        let Ok((mut send, mut recv)) = stream_res else {
            if let Ok(mut b) = buffer.lock() {
                b.push_line(
                    TermLineKind::Stderr,
                    "No se pudo abrir el stream de terminal con el cliente.".to_string(),
                );
                b.exited = true;
                b.connected = false;
            }
            dirty.store(true, Ordering::Release);
            return;
        };

        if send_stream_header(&mut send, &StreamRequest::Terminal)
            .await
            .is_err()
        {
            let _ = send.reset(0u32.into());
            let _ = recv.stop(0u32.into());
            return;
        }

        let mut tx_shutdown = shutdown_rx.clone();
        let tx_shutdown_tx = task_shutdown_tx.clone();
        let tx_task = tokio::spawn(async move {
            loop {
                let cmd = tokio::select! {
                    item = input_rx.recv() => match item {
                        Some(c) => c,
                        None => break,
                    },
                    _ = tx_shutdown.changed() => break,
                };
                if let Ok(encoded) = bincode::serialize(&cmd) {
                    let len = (encoded.len() as u32).to_be_bytes();
                    let write_res = tokio::select! {
                        res = async {
                            send.write_all(&len).await?;
                            send.write_all(&encoded).await
                        } => res,
                        _ = tx_shutdown.changed() => break,
                    };
                    if write_res.is_err() {
                        break;
                    }
                }
            }
            let _ = send.reset(0u32.into());
            let _ = tx_shutdown_tx.send(true);
        });

        let mut read_shutdown = shutdown_rx;
        let rx_shutdown_tx = task_shutdown_tx;
        let rx_task = tokio::spawn(async move {
            loop {
                let mut len_buf = [0u8; 4];
                let read_len = tokio::select! {
                    res = recv.read_exact(&mut len_buf) => res,
                    _ = read_shutdown.changed() => {
                        let _ = recv.stop(0u32.into());
                        break;
                    }
                };
                if read_len.is_err() {
                    break;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                if len == 0 || len > MAX_TERMINAL_MSG_BYTES {
                    let _ = recv.stop(0u32.into());
                    break;
                }
                let mut buf = vec![0u8; len];
                let read_body = tokio::select! {
                    res = recv.read_exact(&mut buf) => res,
                    _ = read_shutdown.changed() => {
                        let _ = recv.stop(0u32.into());
                        break;
                    }
                };
                if read_body.is_err() {
                    break;
                }

                if let Ok(msg) = bincode::deserialize::<TerminalOutput>(&buf) {
                    if let Ok(mut b) = buffer.lock() {
                        match msg {
                            TerminalOutput::Ready { shell, cwd } => {
                                b.connected = true;
                                b.exited = false;
                                b.shell_info = shell.clone();
                                b.cwd = cwd.clone();
                                b.push_line(
                                    TermLineKind::System,
                                    format!("Conectado • Shell: {} • Directorio: {}", shell, cwd),
                                );
                            }
                            TerminalOutput::Stdout(chunk) => {
                                b.push_chunk(TermLineKind::Stdout, &chunk);
                            }
                            TerminalOutput::Stderr(chunk) => {
                                b.push_chunk(TermLineKind::Stderr, &chunk);
                            }
                            TerminalOutput::Exited(code) => {
                                b.flush_pending();
                                b.exited = true;
                                b.connected = false;
                                let msg = match code {
                                    Some(c) => {
                                        format!("Sesión de shell finalizada (código {}).", c)
                                    }
                                    None => "Sesión de shell finalizada.".to_string(),
                                };
                                b.push_line(TermLineKind::System, msg);
                            }
                        }
                    }
                    dirty.store(true, Ordering::Release);
                }
            }
            if let Ok(mut b) = buffer.lock() {
                b.flush_pending();
                if !b.exited {
                    b.exited = true;
                    b.connected = false;
                    b.push_line(
                        TermLineKind::System,
                        "Conexión de terminal cerrada.".to_string(),
                    );
                }
            }
            dirty.store(true, Ordering::Release);
            let _ = rx_shutdown_tx.send(true);
        });

        let _ = tokio::join!(tx_task, rx_task);
    });

    (input_tx, shutdown_tx)
}

impl RemoteTerminalWindow {
    pub fn new(
        info: ClientInfo,
        conn: Connection,
        tokio_handle: tokio::runtime::Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let buffer = Arc::new(Mutex::new(TerminalBuffer::new()));
        let dirty = Arc::new(AtomicBool::new(true));
        let (input_tx, shutdown_tx) =
            spawn_terminal_stream(&tokio_handle, conn.clone(), buffer.clone(), dirty.clone());

        cx.on_release(|view: &mut Self, _cx: &mut App| {
            let _ = view.shutdown_tx.send(true);
        })
        .detach();

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(40))
                .await;
            let keep_alive = this.update(cx, |view, cx| {
                if view.dirty.swap(false, Ordering::AcqRel) {
                    view.scroll_handle.scroll_to_bottom();
                    cx.notify();
                }
            });
            if keep_alive.is_err() {
                break;
            }
        })
        .detach();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        Self {
            hostname: info.hostname,
            os: info.os,
            conn,
            tokio_handle,
            buffer,
            dirty,
            input_tx,
            shutdown_tx,
            raw_pty_mode: false,
            pty_cols: 110,
            pty_rows: 30,
            input_text: String::new(),
            cursor_pos: 0,
            history: Vec::new(),
            history_idx: None,
            scroll_handle: ScrollHandle::new(),
            focus_handle,
            status_hint: "PTY activo • Cambia a \"PTY Directo\" para vim/htop/ssh/Tab o escribe comandos abajo".into(),
        }
    }

    fn toggle_raw_pty_mode(&mut self, cx: &mut Context<Self>) {
        self.raw_pty_mode = !self.raw_pty_mode;
        self.status_hint = if self.raw_pty_mode {
            "Modo PTY Directo: cada tecla (Tab, flechas, Esc, Ctrl+C/D) se envía en vivo al shell".into()
        } else {
            "Modo Línea: edita el comando con historial ↑/↓ y presiona Enter para enviarlo".into()
        };
        cx.notify();
    }

    fn cycle_pty_size(&mut self, cx: &mut Context<Self>) {
        let (cols, rows) = match self.pty_cols {
            80 => (110, 30),
            110 => (140, 40),
            _ => (80, 24),
        };
        self.pty_cols = cols;
        self.pty_rows = rows;
        let _ = self.input_tx.try_send(TerminalInput::Resize { cols, rows });
        self.status_hint = format!("PTY redimensionado a {}x{}", cols, rows).into();
        cx.notify();
    }

    fn restart_shell(&mut self, cx: &mut Context<Self>) {
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut b) = self.buffer.lock() {
            b.flush_pending();
            b.connected = false;
            b.exited = false;
            b.shell_info = "Reconectando...".to_string();
            b.push_line(
                TermLineKind::System,
                "Reiniciando sesión PTY remota...".to_string(),
            );
        }
        let (input_tx, shutdown_tx) = spawn_terminal_stream(
            &self.tokio_handle,
            self.conn.clone(),
            self.buffer.clone(),
            self.dirty.clone(),
        );
        self.input_tx = input_tx;
        self.shutdown_tx = shutdown_tx;
        self.status_hint = "Nueva sesión PTY iniciada.".into();
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn char_to_byte_idx(s: &str, char_idx: usize) -> usize {
        s.char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or(s.len())
    }

    fn insert_at_cursor(&mut self, text: &str) {
        let char_count = self.input_text.chars().count();
        self.cursor_pos = self.cursor_pos.min(char_count);
        let byte_idx = Self::char_to_byte_idx(&self.input_text, self.cursor_pos);
        self.input_text.insert_str(byte_idx, text);
        self.cursor_pos += text.chars().count();
    }

    fn backspace_at_cursor(&mut self) {
        if self.cursor_pos == 0 {
            return;
        }
        let start = Self::char_to_byte_idx(&self.input_text, self.cursor_pos - 1);
        let end = Self::char_to_byte_idx(&self.input_text, self.cursor_pos);
        self.input_text.replace_range(start..end, "");
        self.cursor_pos -= 1;
    }

    fn delete_at_cursor(&mut self) {
        let char_count = self.input_text.chars().count();
        if self.cursor_pos >= char_count {
            return;
        }
        let start = Self::char_to_byte_idx(&self.input_text, self.cursor_pos);
        let end = Self::char_to_byte_idx(&self.input_text, self.cursor_pos + 1);
        self.input_text.replace_range(start..end, "");
    }

    fn submit_command(&mut self, cx: &mut Context<Self>) {
        let cmd = self.input_text.trim_end_matches(['\r', '\n']).to_string();
        self.input_text.clear();
        self.cursor_pos = 0;
        self.history_idx = None;

        if cmd.trim().eq_ignore_ascii_case("clear") || cmd.trim().eq_ignore_ascii_case("cls") {
            self.clear_output(cx);
            return;
        }

        if !cmd.trim().is_empty() && self.history.last().map(|s| s.as_str()) != Some(cmd.as_str()) {
            self.history.push(cmd.clone());
            if self.history.len() > 100 {
                self.history.remove(0);
            }
        }

        if let Ok(mut b) = self.buffer.lock() {
            b.flush_pending();
            b.push_line(TermLineKind::Command, format!("$ {}", cmd));
        }

        if self.input_tx.try_send(TerminalInput::Command(cmd)).is_err() {
            self.status_hint =
                "Sesión cerrada. Haz clic en \"Reiniciar\" para abrir un nuevo shell.".into();
        }
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn send_interrupt(&mut self, cx: &mut Context<Self>) {
        let _ = self.input_tx.try_send(TerminalInput::Interrupt);
        self.scroll_handle.scroll_to_bottom();
        cx.notify();
    }

    fn clear_output(&mut self, cx: &mut Context<Self>) {
        if let Ok(mut b) = self.buffer.lock() {
            b.lines.clear();
            b.pending_stdout.clear();
            b.pending_stderr.clear();
        }
        cx.notify();
    }

    fn paste_clipboard(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            if let Some(text) = item.text() {
                if self.raw_pty_mode {
                    let _ = self
                        .input_tx
                        .try_send(TerminalInput::RawBytes(text.into_bytes()));
                } else {
                    let single_line = text.replace(['\r', '\n'], " ");
                    self.insert_at_cursor(&single_line);
                }
                cx.notify();
            }
        }
    }

    fn copy_output(&mut self, cx: &mut Context<Self>) {
        if let Ok(b) = self.buffer.lock() {
            cx.write_to_clipboard(ClipboardItem::new_string(b.all_text()));
            self.status_hint = "Salida de la terminal copiada al portapapeles.".into();
            cx.notify();
        }
    }

    fn handle_raw_pty_key(&mut self, ev: &KeyDownEvent, cx: &mut Context<Self>) {
        let mods = ev.keystroke.modifiers;
        let key = ev.keystroke.key.to_lowercase();

        if (mods.control || mods.platform) && key == "v" {
            self.paste_clipboard(cx);
            return;
        }
        if mods.control && key.len() == 1 {
            if let Some(ch) = key.chars().next() {
                if ch.is_ascii_alphabetic() {
                    let ctrl_byte = (ch.to_ascii_lowercase() as u8) - b'a' + 1;
                    let _ = self
                        .input_tx
                        .try_send(TerminalInput::RawBytes(vec![ctrl_byte]));
                    return;
                }
            }
        }

        let bytes: Option<Vec<u8>> = match key.as_str() {
            "enter" | "return" => Some(vec![b'\r']),
            "backspace" => Some(vec![0x7f]),
            "tab" => Some(vec![b'\t']),
            "escape" => Some(vec![0x1b]),
            "up" | "arrowup" => Some(b"\x1b[A".to_vec()),
            "down" | "arrowdown" => Some(b"\x1b[B".to_vec()),
            "right" | "arrowright" => Some(b"\x1b[C".to_vec()),
            "left" | "arrowleft" => Some(b"\x1b[D".to_vec()),
            "home" => Some(b"\x1b[H".to_vec()),
            "end" => Some(b"\x1b[F".to_vec()),
            "delete" => Some(b"\x1b[3~".to_vec()),
            "pageup" => Some(b"\x1b[5~".to_vec()),
            "pagedown" => Some(b"\x1b[6~".to_vec()),
            _ => ev
                .keystroke
                .key_char
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(|s| s.as_bytes().to_vec()),
        };

        if let Some(b) = bytes {
            let _ = self.input_tx.try_send(TerminalInput::RawBytes(b));
        }
    }

    fn header_btn(
        &self,
        id: &'static str,
        label: &str,
        bg: gpui::Rgba,
        on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> AnyElement {
        div()
            .id(id)
            .flex_shrink_0()
            .whitespace_nowrap()
            .px_2p5()
            .py_1()
            .rounded_md()
            .bg(bg)
            .hover(|s| s.bg(rgb(0x3f3f46)))
            .cursor_pointer()
            .text_xs()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(rgb(0xffffff))
            .on_click(on_click)
            .child(label.to_string())
            .into_any_element()
    }
}

impl Render for RemoteTerminalWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (lines, pending_out, pending_err, shell_info, cwd, connected, exited) = self
            .buffer
            .lock()
            .map(|b| {
                (
                    b.lines.iter().cloned().collect::<Vec<_>>(),
                    strip_ansi_codes(&b.pending_stdout),
                    strip_ansi_codes(&b.pending_stderr),
                    b.shell_info.clone(),
                    b.cwd.clone(),
                    b.connected,
                    b.exited,
                )
            })
            .unwrap_or_else(|_| {
                (
                    Vec::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    false,
                    true,
                )
            });

        let dot_color = if connected {
            rgb(0x22c55e)
        } else if exited {
            rgb(0xef4444)
        } else {
            rgb(0xeab308)
        };

        let cursor_byte = Self::char_to_byte_idx(&self.input_text, self.cursor_pos);
        let input_display = if self.input_text.is_empty() {
            "Escribe un comando y presiona Enter...".to_string()
        } else {
            format!(
                "{}▌{}",
                &self.input_text[..cursor_byte],
                &self.input_text[cursor_byte..]
            )
        };

        let size_label = format!("{}×{}", self.pty_cols, self.pty_rows);

        div()
            .id("remote-terminal-root")
            .track_focus(&self.focus_handle)
            .size_full()
            .font_family(system_font_name())
            .bg(rgb(0x09090b))
            .text_color(rgb(0xe4e4e7))
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _ev: &MouseDownEvent, window, cx| {
                    window.focus(&view.focus_handle, cx);
                }),
            )
            .on_key_down(cx.listener(|view, ev: &KeyDownEvent, _, cx| {
                if view.raw_pty_mode {
                    view.handle_raw_pty_key(ev, cx);
                    return;
                }

                let mods = ev.keystroke.modifiers;
                let key = ev.keystroke.key.to_lowercase();

                if (mods.control || mods.platform) && key == "v" {
                    view.paste_clipboard(cx);
                    return;
                }
                if mods.control && key == "c" {
                    if !view.input_text.is_empty() {
                        view.input_text.clear();
                        view.cursor_pos = 0;
                        cx.notify();
                    } else {
                        view.send_interrupt(cx);
                    }
                    return;
                }
                if mods.control && key == "l" {
                    view.clear_output(cx);
                    return;
                }
                if mods.control && key == "u" {
                    view.input_text.clear();
                    view.cursor_pos = 0;
                    cx.notify();
                    return;
                }

                match key.as_str() {
                    "enter" | "return" => view.submit_command(cx),
                    "backspace" => {
                        view.backspace_at_cursor();
                        cx.notify();
                    }
                    "delete" => {
                        view.delete_at_cursor();
                        cx.notify();
                    }
                    "left" | "arrowleft" => {
                        if view.cursor_pos > 0 {
                            view.cursor_pos -= 1;
                            cx.notify();
                        }
                    }
                    "right" | "arrowright" => {
                        let len = view.input_text.chars().count();
                        if view.cursor_pos < len {
                            view.cursor_pos += 1;
                            cx.notify();
                        }
                    }
                    "home" => {
                        view.cursor_pos = 0;
                        cx.notify();
                    }
                    "end" => {
                        view.cursor_pos = view.input_text.chars().count();
                        cx.notify();
                    }
                    "up" | "arrowup" => {
                        if !view.history.is_empty() {
                            let next_idx = match view.history_idx {
                                None => view.history.len() - 1,
                                Some(0) => 0,
                                Some(i) => i - 1,
                            };
                            view.history_idx = Some(next_idx);
                            view.input_text = view.history[next_idx].clone();
                            view.cursor_pos = view.input_text.chars().count();
                            cx.notify();
                        }
                    }
                    "down" | "arrowdown" => {
                        if let Some(i) = view.history_idx {
                            if i + 1 < view.history.len() {
                                view.history_idx = Some(i + 1);
                                view.input_text = view.history[i + 1].clone();
                            } else {
                                view.history_idx = None;
                                view.input_text.clear();
                            }
                            view.cursor_pos = view.input_text.chars().count();
                            cx.notify();
                        }
                    }
                    "escape" => {
                        view.input_text.clear();
                        view.cursor_pos = 0;
                        view.history_idx = None;
                        cx.notify();
                    }
                    _ => {
                        if !mods.control && !mods.alt && !mods.platform {
                            if let Some(ref kc) = ev.keystroke.key_char {
                                if !kc.chars().any(|c| c.is_control()) {
                                    view.insert_at_cursor(kc);
                                    cx.notify();
                                }
                            }
                        }
                    }
                }
            }))
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_2p5()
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
                                    .flex_shrink_0()
                                    .w(px(8.0))
                                    .h(px(8.0))
                                    .rounded_full()
                                    .bg(dot_color),
                            )
                            .child(
                                div()
                                    .min_w(px(0.0))
                                    .truncate()
                                    .font_weight(gpui::FontWeight::BOLD)
                                    .text_sm()
                                    .text_color(rgb(0xffffff))
                                    .child(format!(
                                        "Terminal — {} ({})",
                                        self.hostname,
                                        self.os.to_uppercase()
                                    )),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_md()
                                    .bg(rgb(0x27272a))
                                    .text_xs()
                                    .text_color(rgb(0x38bdf8))
                                    .child(shell_info),
                            )
                            .when(!cwd.is_empty(), |this| {
                                this.child(
                                    div()
                                        .min_w(px(0.0))
                                        .max_w(px(220.0))
                                        .truncate()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_md()
                                        .bg(rgb(0x18181b))
                                        .font_family(mono_font_name())
                                        .text_xs()
                                        .text_color(rgb(0xa1a1aa))
                                        .child(cwd),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(self.header_btn(
                                "term-mode-toggle",
                                if self.raw_pty_mode {
                                    "Modo: PTY Directo"
                                } else {
                                    "Modo: Línea"
                                },
                                if self.raw_pty_mode {
                                    rgb(0x4f46e5)
                                } else {
                                    rgb(0x27272a)
                                },
                                cx.listener(|view, _, _, cx| {
                                    view.toggle_raw_pty_mode(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-resize",
                                &size_label,
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.cycle_pty_size(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-restart",
                                "Reiniciar",
                                if exited { rgb(0x16a34a) } else { rgb(0x27272a) },
                                cx.listener(|view, _, _, cx| {
                                    view.restart_shell(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-interrupt",
                                "Ctrl+C",
                                rgb(0x991b1b),
                                cx.listener(|view, _, _, cx| {
                                    view.send_interrupt(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-paste",
                                "Pegar",
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.paste_clipboard(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-copy",
                                "Copiar Salida",
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.copy_output(cx);
                                }),
                            ))
                            .child(self.header_btn(
                                "term-clear",
                                "Limpiar",
                                rgb(0x27272a),
                                cx.listener(|view, _, _, cx| {
                                    view.clear_output(cx);
                                }),
                            )),
                    ),
            )
            .child(
                div()
                    .id("term-output-scroll")
                    .track_scroll(&self.scroll_handle)
                    .flex_1()
                    .w_full()
                    .min_w(px(0.0))
                    .overflow_y_scroll()
                    .p_4()
                    .bg(rgb(0x09090b))
                    .font_family(mono_font_name())
                    .text_xs()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .children(lines.into_iter().enumerate().map(|(idx, line)| {
                        let copy_text = line.plain.clone();
                        let row = div()
                            .id(("term-line", idx))
                            .w_full()
                            .min_w(px(0.0))
                            .px_1()
                            .rounded_sm()
                            .hover(|s| s.bg(rgb(0x18181b)))
                            .cursor_pointer()
                            .flex()
                            .flex_wrap()
                            .on_click(cx.listener(move |view, _, _, cx| {
                                if !copy_text.is_empty() {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_text.clone(),
                                    ));
                                    view.status_hint = "Línea copiada al portapapeles.".into();
                                    cx.notify();
                                }
                            }));

                        if line.spans.is_empty() {
                            row.child(" ")
                        } else {
                            row.children(line.spans.into_iter().map(|sp| {
                                let mut d = div().text_color(rgb(sp.color));
                                if sp.bold {
                                    d = d.font_weight(gpui::FontWeight::BOLD);
                                }
                                d.child(sp.text)
                            }))
                        }
                    }))
                    .when(!pending_out.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .text_color(rgb(0xe4e4e7))
                                .child(pending_out),
                        )
                    })
                    .when(!pending_err.is_empty(), |this| {
                        this.child(
                            div()
                                .w_full()
                                .min_w(px(0.0))
                                .text_color(rgb(0xf87171))
                                .child(pending_err),
                        )
                    }),
            )
            .when(!self.raw_pty_mode, |this| {
                this.child(
                    div()
                        .w_full()
                        .px_4()
                        .py_2p5()
                        .bg(rgb(0x141418))
                        .border_t_1()
                        .border_color(rgb(0x27272a))
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_family(mono_font_name())
                                .text_sm()
                                .font_weight(gpui::FontWeight::BOLD)
                                .text_color(rgb(0x38bdf8))
                                .child("$"),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .px_2p5()
                                .py_1p5()
                                .rounded_md()
                                .bg(rgb(0x09090b))
                                .border_1()
                                .border_color(rgb(0x27272a))
                                .font_family(mono_font_name())
                                .text_xs()
                                .truncate()
                                .text_color(if self.input_text.is_empty() {
                                    rgb(0x71717a)
                                } else {
                                    rgb(0xffffff)
                                })
                                .child(input_display),
                        )
                        .child(self.header_btn(
                            "term-run",
                            "Ejecutar",
                            rgb(0x16a34a),
                            cx.listener(|view, _, _, cx| {
                                view.submit_command(cx);
                            }),
                        )),
                )
            })
            .child(
                div()
                    .w_full()
                    .px_4()
                    .py_1()
                    .bg(rgb(0x101013))
                    .border_t_1()
                    .border_color(rgb(0x27272a))
                    .text_xs()
                    .text_color(rgb(0x71717a))
                    .truncate()
                    .child(self.status_hint.clone()),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ansi_sgr_colors_and_plain_text() {
        let raw = "\x1b[1;32mOK\x1b[0m \x1b]0;Title\x07hello\r";
        let (plain, spans) = parse_ansi_line(raw, 0xe4e4e7);
        assert_eq!(plain, "OK hello");
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text, "OK");
        assert_eq!(spans[0].color, 0x4ade80);
        assert!(spans[0].bold);
        assert_eq!(spans[1].text, " hello");
        assert!(!spans[1].bold);
    }

    #[test]
    fn terminal_buffer_bounds_scrollback() {
        let mut buf = TerminalBuffer::new();
        for i in 0..(MAX_TERMINAL_LINES + 250) {
            buf.push_chunk(TermLineKind::Stdout, &format!("line {}\n", i));
        }
        assert_eq!(buf.lines.len(), MAX_TERMINAL_LINES);
        assert!(buf
            .lines
            .back()
            .unwrap()
            .plain
            .contains(&format!("{}", MAX_TERMINAL_LINES + 249)));
    }
}

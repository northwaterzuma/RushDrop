use mdm_ipc::{
    ControlIpcSession, TaskCoordinator, default_data_directory, default_log_directory,
};
use rushdrop_mcp::{McpBackend, McpServer};
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

enum Framing {
    Line,
    ContentLength,
}

fn read_next_stdio_message<R: BufRead>(reader: &mut R) -> io::Result<Option<(serde_json::Value, Framing)>> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let len: usize = rest.trim().parse().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("Bad Content-Length: {}", e))
            })?;
            if len == 0 || len > mdm_ipc::MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MCP Content-Length frame out of bounds",
                ));
            }
            // Drain remaining HTTP-style header lines up to empty line
            loop {
                line.clear();
                let hn = reader.read_line(&mut line)?;
                if hn == 0 || line.trim().is_empty() {
                    break;
                }
            }
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body)?;
            let val: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            return Ok(Some((val, Framing::ContentLength)));
        }
        let val: serde_json::Value = serde_json::from_str(trimmed).unwrap_or_default();
        return Ok(Some((val, Framing::Line)));
    }
}

fn main() -> io::Result<()> {
    let mut data_dir: Option<PathBuf> = None;
    let mut log_dir: Option<PathBuf> = None;
    let mut allow_autostart = true;
    let mut in_memory = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => {
                if let Some(p) = args.next() {
                    data_dir = Some(PathBuf::from(p));
                }
            }
            "--log-dir" => {
                if let Some(p) = args.next() {
                    log_dir = Some(PathBuf::from(p));
                }
            }
            "--no-autostart" => {
                allow_autostart = false;
            }
            "--in-memory" => {
                in_memory = true;
            }
            _ => {}
        }
    }

    let server = McpServer::default_stdio_read_add_control();
    let mut backend = if in_memory {
        McpBackend::InMemory {
            coordinator: TaskCoordinator::new(),
        }
    } else {
        McpBackend::LiveDaemon {
            session: ControlIpcSession::new(),
            data_dir: data_dir.unwrap_or_else(default_data_directory),
            log_dir: log_dir.unwrap_or_else(default_log_directory),
            allow_autostart,
        }
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    while let Some((req, framing)) = read_next_stdio_message(&mut reader)? {
        if let Some(resp) = server.handle_message(&req, &mut backend, current_epoch_ms()) {
            let payload = serde_json::to_string(&resp).unwrap_or_default();
            match framing {
                Framing::Line => {
                    writeln!(writer, "{}", payload)?;
                }
                Framing::ContentLength => {
                    write!(writer, "Content-Length: {}\r\n\r\n{}", payload.len(), payload)?;
                }
            }
            writer.flush()?;
        }
    }
    Ok(())
}

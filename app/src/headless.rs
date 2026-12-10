//! Start the desktop app's MCP service without creating a Tauri runtime.

use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Context;
use tracing_subscriber::prelude::*;

use crate::{certs, config, mcp, state::App};

pub fn run_headless() -> i32 {
    match config::Paths::resolve().and_then(|paths| {
        #[cfg(windows)]
        // Attach only if launched from a console. This never creates a new one.
        unsafe {
            use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
        init_logging(&paths)?;
        if let Err(e) = serve(paths) {
            tracing::error!("{e:#}");
            Ok(1)
        } else {
            Ok(0)
        }
    }) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("openComposer headless: {e:#}");
            1
        }
    }
}

#[tokio::main]
async fn serve(paths: config::Paths) -> anyhow::Result<()> {
    #[cfg(windows)]
    let _instance = windows_instance()?;

    let shutdown = shutdown_signal()?;
    tokio::pin!(shutdown);
    let app = App::new_headless(paths);
    app.set_emitter(Box::new(|event, payload| {
        if event == "attention" {
            let title = payload["title"].as_str().unwrap_or("A request needs approval");
            tracing::warn!(kind = payload["kind"].as_str(), title = ?title, "Approval required; left pending");
        } else {
            // Events such as "config" include secrets. Log only their names.
            tracing::debug!(event, "App event");
        }
    }));

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        "openComposer headless starting"
    );
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let mut server = tokio::select! {
        _ = &mut shutdown => return Ok(()),
        result = async {
            let identity = load_identity(&app.paths.identity()).await?;
            app.use_identity(identity);
            mcp::restart_fixed(app.clone(), stopped).await
        } => result?,
    };
    tracing::info!(url = %mcp::status().url, "MCP listening");

    tokio::select! {
        _ = &mut shutdown => {
            tracing::info!("openComposer headless stopping");
            let _ = stop.send(());
            if tokio::time::timeout(Duration::from_secs(3), &mut server).await.is_err() {
                server.abort();
                let _ = server.await;
            }
            Ok(())
        }
        res = &mut server => {
            res?;
            anyhow::bail!("MCP server stopped unexpectedly");
        }
    }
}

async fn load_identity(path: &Path) -> anyhow::Result<certs::StoredIdentity> {
    // A detached thread bounds startup even if the OS keyring service stops responding.
    let (tx, rx) = tokio::sync::oneshot::channel();
    let path = path.to_path_buf();
    std::thread::Builder::new()
        .name("identity".into())
        .spawn(move || {
            let _ = tx.send(certs::load_unattended(&path));
        })?;
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .context("timed out reading the saved identity from the OS keyring")??
        .context("could not unlock the saved identity from the OS keyring")?
        .context(
            "no client identity is saved; import a certificate and key in openComposer Settings",
        )
}

#[cfg(windows)]
fn windows_instance() -> anyhow::Result<impl Drop> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    struct Instance(HANDLE);
    impl Drop for Instance {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    // The Tauri single-instance plugin uses this mutex for the app's bundle identifier.
    // The handle reserves the name. Headless mode has no window for GUI launch forwarding.
    let config: serde_json::Value = serde_json::from_str(include_str!("../tauri.conf.json"))?;
    let id = config["identifier"]
        .as_str()
        .context("missing app identifier")?;
    let name: Vec<u16> = format!("{id}-sim").encode_utf16().chain([0]).collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    let error = unsafe { GetLastError() };
    if handle.is_null() {
        return Err(io::Error::from_raw_os_error(error as i32))
            .context("could not check for another openComposer instance");
    }
    let instance = Instance(handle);
    anyhow::ensure!(
        error != ERROR_ALREADY_EXISTS,
        "openComposer is already running; close it before starting headless mode"
    );
    Ok(instance)
}

#[cfg(windows)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};

    let (mut interrupt, mut console_break, mut close, mut logoff, mut shutdown) = (
        ctrl_c()?,
        ctrl_break()?,
        ctrl_close()?,
        ctrl_logoff()?,
        ctrl_shutdown()?,
    );
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = console_break.recv() => {},
            _ = close.recv() => {},
            _ = logoff.recv() => {},
            _ = shutdown.recv() => {},
        }
    })
}

#[cfg(unix)]
fn shutdown_signal() -> io::Result<impl Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};

    let (mut interrupt, mut terminate) = (
        signal(SignalKind::interrupt())?,
        signal(SignalKind::terminate())?,
    );
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {},
            _ = terminate.recv() => {},
        }
    })
}

fn init_logging(paths: &config::Paths) -> anyhow::Result<()> {
    let path = paths.logs().join("headless.log");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    config::restrict(&path);
    let file = CappedLog(Mutex::new(file));
    let filter = tracing_subscriber::EnvFilter::try_from_env("OPENCOMPOSER_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(io::stderr))
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(file),
        )
        .try_init()?;
    Ok(())
}

struct CappedLog(Mutex<File>);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CappedLog {
    type Writer = &'a Self;

    fn make_writer(&'a self) -> Self::Writer {
        self
    }
}

impl Write for &CappedLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        const MAX_BYTES: usize = 1024 * 1024;
        let written = buf.len().min(MAX_BYTES);
        let mut file = self.0.lock().unwrap();
        if file.seek(SeekFrom::End(0))? + written as u64 > MAX_BYTES as u64 {
            file.set_len(0)?;
            file.rewind()?;
        }
        file.write_all(&buf[..written])?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.lock().unwrap().flush()
    }
}

#![forbid(unsafe_code)]
use batterybridge_core::*;
use batterybridge_ipc as ipc;
use batterybridge_platform::{Platform, PowerEvent};
use batterybridge_service::Service;
use clap::Parser;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(version, about = "BatteryBridge privileged charge-policy service")]
struct Args {
    /// Override the platform's default configuration path.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Override the platform's local IPC endpoint.
    #[arg(long)]
    socket: Option<String>,
    /// Increase log verbosity (-v or -vv).
    #[arg(short,action=clap::ArgAction::Count)]
    verbose: u8,
}
enum Event {
    Connection(ipc::Stream, Option<Request>),
    Shutdown,
    #[cfg(target_os = "macos")]
    Sleep(
        batterybridge_platform::macos::power::SleepAck,
        batterybridge_service::SleepNotice,
    ),
    Wake(i64),
}

// While sleep is pending, only history can be served without touching hardware.
// Read that frame on the accept thread so a stalled client cannot delay IOKit.
fn incoming(mut stream: ipc::Stream, sleeping: bool) -> Option<Event> {
    let request = if sleeping {
        let request = ipc::receive::<Request>(&mut stream).ok()?;
        if !matches!(request.command, Command::SleepHistory) {
            return None;
        }
        Some(request)
    } else {
        None
    };
    Some(Event::Connection(stream, request))
}
fn run() -> Result<()> {
    let args = Args::parse();
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        match args.verbose {
            0 => "warn",
            1 => "info",
            _ => "debug",
        }
        .into()
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
    let endpoint = args.socket.unwrap_or_else(ipc::endpoint);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let parent = std::path::Path::new(&endpoint)
            .parent()
            .ok_or_else(|| Error::ConfigurationError("socket parent missing".into()))?;
        let meta = std::fs::metadata(parent)
            .map_err(|e| Error::io("socket directory must be created by service manager", e))?;
        if meta.mode() & 0o022 != 0 {
            return Err(Error::PermissionDenied(
                "socket directory must not be group/world writable".into(),
            ));
        }
    }
    let mut service = Service::new(
        Platform::discover()?,
        args.config.unwrap_or_else(ipc::config_path),
    )?;
    let listener = ipc::listen(&endpoint)?;
    let (tx, rx) = mpsc::channel();
    let stop = tx.clone();
    ctrlc::set_handler(move || {
        let _ = stop.send(Event::Shutdown);
    })
    .map_err(|e| Error::PlatformError(format!("signal handler: {e}")))?;
    let power_tx = tx.clone();
    #[cfg(target_os = "macos")]
    let observer = service.sleep_observer();
    let sleeping = batterybridge_platform::watch_power(move |event| {
        let _ = power_tx.send(match event {
            #[cfg(target_os = "macos")]
            PowerEvent::Sleep(ack) => Event::Sleep(ack, observer.notice()),
            PowerEvent::Wake => Event::Wake(chrono::Utc::now().timestamp_millis()),
        });
    })?;
    let sleep_flag = sleeping.clone();
    let pending = Arc::new(AtomicUsize::new(0));
    let accepted = pending.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    // Only this accept thread increments; the policy thread only
                    // decrements, so this check cannot over-reserve a queue slot.
                    if accepted.load(Ordering::Acquire) >= 8 {
                        continue;
                    }
                    let Some(event) = incoming(stream, sleep_flag.load(Ordering::SeqCst)) else {
                        continue;
                    };
                    accepted.fetch_add(1, Ordering::AcqRel);
                    if tx.send(event).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    tracing::warn!(error=%e,"IPC accept failed");
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }
    });
    service.tick();
    let interval = Duration::from_secs(30);
    let mut next_tick = Instant::now() + interval;
    loop {
        if Instant::now() >= next_tick {
            service.periodic_tick(sleeping.load(Ordering::SeqCst));
            next_tick = Instant::now() + interval;
        }
        match rx.recv_timeout(next_tick.saturating_duration_since(Instant::now())) {
            Ok(Event::Shutdown) => break,
            Ok(Event::Wake(at_ms)) => {
                service.wake_at(at_ms);
                next_tick = Instant::now() + interval;
            }
            #[cfg(target_os = "macos")]
            Ok(Event::Sleep(ack, notice)) => {
                if let Err(e) = service.on_sleep_notice(notice) {
                    tracing::error!(error=%e,"failed to prepare charging for sleep");
                }
                drop(ack);
            }
            Ok(Event::Connection(mut stream, history)) => {
                pending.fetch_sub(1, Ordering::SeqCst);
                let request = match history {
                    Some(request) => Ok(request),
                    None if sleeping.load(Ordering::SeqCst) || service.wake_pending() => continue,
                    None => ipc::receive::<Request>(&mut stream),
                };
                let response = match request {
                    Ok(request) => service.handle(request),
                    Err(e) => Response::Error(e),
                };
                if let Err(e) = ipc::send(&mut stream, &response) {
                    tracing::debug!(error=%e,"IPC response failed");
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Orderly stop only. SIGKILL, power loss and a forced OS shutdown never get
    // here; see docs/service.md for what each backend leaves behind.
    let result = service.shutdown();
    refuse_queued(&rx);
    #[cfg(unix)]
    {
        let _ = std::fs::remove_file(endpoint);
    }
    result
}
/// Answer connections that were accepted before the stop with an explicit refusal.
/// The request is read first: closing a socket that still holds unread data can
/// reset the connection and replace the refusal with a transport error. The
/// whole drain is bounded so a stalled client cannot hold up the stop.
fn refuse_queued(rx: &mpsc::Receiver<Event>) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let Ok(Event::Connection(mut stream, history)) = rx.try_recv() else {
            break;
        };
        if history.is_none() {
            let _ = ipc::receive::<Request>(&mut stream);
        }
        let refusal = Response::Error(Error::ServiceUnavailable("service is shutting down".into()));
        let _ = ipc::send(&mut stream, &refusal);
    }
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn sleeping_listener_forwards_only_history_and_preserves_the_request_version() {
        let endpoint = std::env::temp_dir()
            .join(format!("bb-sleep-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let listener = ipc::listen(&endpoint).unwrap();
        for command in [Command::Pause, Command::Status, Command::SleepHistory] {
            let allowed = matches!(command, Command::SleepHistory);
            let name = endpoint.clone();
            let client = std::thread::spawn(move || ipc::call_at(&name, command));
            let stream = listener.incoming().next().unwrap().unwrap();
            let event = incoming(stream, true);
            if allowed {
                let Some(Event::Connection(mut stream, Some(request))) = event else {
                    panic!("sleep history must reach the policy thread")
                };
                request.validate().unwrap();
                assert!(matches!(request.command, Command::SleepHistory));
                ipc::send(&mut stream, &Response::SleepHistory(vec![])).unwrap();
                assert!(matches!(
                    client.join().unwrap(),
                    Ok(Response::SleepHistory(_))
                ));
            } else {
                assert!(event.is_none());
                assert!(client.join().unwrap().is_err());
            }
        }
        #[cfg(unix)]
        {
            drop(listener);
            let _ = std::fs::remove_file(&endpoint);
            let _ = std::fs::remove_file(std::path::Path::new(&endpoint).with_extension("lock"));
        }
    }

    #[test]
    fn queued_clients_receive_the_shutdown_refusal_not_a_transport_error() {
        let endpoint = std::env::temp_dir()
            .join(format!("bb-queued-{}", std::process::id()))
            .to_string_lossy()
            .into_owned();
        let listener = ipc::listen(&endpoint).unwrap();
        let (tx, rx) = mpsc::channel();
        let accept = std::thread::spawn(move || {
            for _ in 0..2 {
                let stream = listener.incoming().next().unwrap().unwrap();
                tx.send(Event::Connection(stream, None)).unwrap();
            }
        });
        let clients: Vec<_> = (0..2)
            .map(|_| {
                let endpoint = endpoint.clone();
                std::thread::spawn(move || ipc::call_at(&endpoint, Command::Status))
            })
            .collect();
        accept.join().unwrap();
        refuse_queued(&rx);
        for client in clients {
            assert!(matches!(
                client.join().unwrap(),
                Err(Error::ServiceUnavailable(message)) if message.contains("shutting down")
            ));
        }
        #[cfg(unix)]
        let _ = std::fs::remove_file(endpoint);
    }
}

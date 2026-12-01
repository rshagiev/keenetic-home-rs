use serde::Deserialize;
use std::{
    fs,
    io::{self, BufRead, Write},
    os::unix::fs::PermissionsExt,
    process::{Command, ExitCode, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, channel},
    thread,
    time::{Duration, Instant},
};

const PROFILE_PATH: &str = "/var/lib/homebridge/exit-scene.json";
const DOOR_DELAY: Duration = Duration::from_secs(23);
const MAX_LATENESS: Duration = Duration::from_secs(3);
const COOLDOWN: Duration = Duration::from_secs(60);

type Result<T> = std::result::Result<T, &'static str>;

#[derive(Deserialize)]
struct Profile {
    intercom: String,
}

impl Profile {
    fn read() -> Result<Self> {
        let file = fs::File::open(PROFILE_PATH).map_err(|_| "exit scene profile unavailable")?;
        let mode = file
            .metadata()
            .map_err(|_| "exit scene profile metadata unavailable")?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err("exit scene profile permissions are too broad");
        }
        let profile: Self =
            serde_json::from_reader(file).map_err(|_| "invalid exit scene profile")?;
        if profile.intercom.len() != 12
            || !profile
                .intercom
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Err("invalid exit scene intercom reference");
        }
        Ok(profile)
    }

    fn door_command(&self, dry_run: bool) -> Command {
        let mut command = Command::new("/ufanet/ufanet-media");
        command.args(["open", "/var/lib/ufanet", &self.intercom]);
        if dry_run {
            command.arg("--dry-run");
        }
        command.env("SSL_CERT_FILE", "/etc/ssl/certs/ca-certificates.crt");
        command
    }
}

#[derive(Default)]
struct Timer {
    pending: Option<Instant>,
    cooldown: Option<Instant>,
}

enum Expiry {
    Open(Instant),
    Stale,
}

impl Timer {
    fn start(&mut self, now: Instant) -> bool {
        if self.pending.is_some() || self.cooldown.is_some_and(|until| now < until) {
            return false;
        }
        self.pending = Some(now + DOOR_DELAY);
        self.cooldown = Some(now + COOLDOWN);
        true
    }

    fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }

    fn expire(&mut self, now: Instant) -> Option<Expiry> {
        let deadline = self.pending.filter(|deadline| now >= *deadline)?;
        self.pending = None;
        Some(if now <= deadline + MAX_LATENESS {
            Expiry::Open(deadline + MAX_LATENESS)
        } else {
            Expiry::Stale
        })
    }
}

struct Input {
    id: u32,
    on: bool,
}

fn input() -> Receiver<Input> {
    let (sender, receiver) = channel();
    thread::spawn(move || {
        for line in io::stdin()
            .lock()
            .lines()
            .map_while(std::result::Result::ok)
        {
            let Some((id, verb)) = line.split_once(' ') else {
                continue;
            };
            let Ok(id) = id.parse() else {
                continue;
            };
            let on = match verb {
                "on" => true,
                "off" => false,
                _ => continue,
            };
            if sender.send(Input { id, on }).is_err() {
                break;
            }
        }
    });
    receiver
}

fn notify(id: u32, on: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    let state = if on { "on" } else { "off" };
    writeln!(out, "{id} {state}")
        .and_then(|()| out.flush())
        .map_err(|_| "could not report exit switch status")
}

fn schedule(label: &'static str, mut command: Command, latest_start: Option<Instant>) {
    thread::spawn(move || {
        if latest_start.is_some_and(|cutoff| Instant::now() > cutoff) {
            eprintln!("Skipped intercom command after timer expired");
            return;
        }
        let response = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if response.is_ok_and(|status| status.success()) {
            eprintln!("{label} acknowledged");
        } else {
            eprintln!("{label} did not return success");
        }
    });
}

fn apple_tv_command() -> Command {
    let mut command = Command::new("/bin/busybox");
    command.args([
        "timeout",
        "14",
        "/opt/homebridge/exit-scene/kn1012-apple-tv",
        "sleep",
    ]);
    command
}

fn worker(profile: Profile) -> Result<()> {
    let mut timer = Timer::default();
    let stdin = input();
    notify(0, false)?;
    loop {
        let message = match timer.pending {
            Some(deadline) => {
                stdin.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => stdin.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match message {
            Ok(message) => {
                if message.on {
                    if timer.start(Instant::now()) {
                        schedule("Apple TV sleep", apple_tv_command(), None);
                    }
                } else if timer.cancel() {
                    eprintln!("Pending intercom command cancelled");
                }
                notify(message.id, timer.pending.is_some())?;
            }
            Err(RecvTimeoutError::Timeout) => match timer.expire(Instant::now()) {
                Some(Expiry::Open(latest_start)) => {
                    notify(0, false)?;
                    schedule(
                        "Home entrance intercom",
                        profile.door_command(false),
                        Some(latest_start),
                    );
                }
                Some(Expiry::Stale) => {
                    notify(0, false)?;
                    eprintln!("Skipped intercom command after timer expired");
                }
                None => {}
            },
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

fn run() -> Result<()> {
    let profile = Profile::read()?;
    match std::env::args().nth(1).as_deref() {
        Some("worker") => worker(profile),
        Some("check") => {
            let result = profile
                .door_command(true)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status()
                .map_err(|_| "could not start the Rust intercom check")?;
            if !result.success() {
                return Err("Rust intercom dry-run failed");
            }
            println!("Rust exit scene profile and door dry-run verified");
            Ok(())
        }
        _ => Err("expected worker or check"),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("exit scene: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn honors_delay_cooldown_and_cancel() {
        let start = Instant::now();
        let mut timer = Timer::default();
        assert!(timer.start(start));
        assert!(!timer.start(start + Duration::from_secs(10)));
        assert!(timer.expire(start + Duration::from_millis(22_999)).is_none());
        assert!(matches!(
            timer.expire(start + Duration::from_secs(23)),
            Some(Expiry::Open(_))
        ));
        assert!(!timer.start(start + Duration::from_secs(59)));
        assert!(timer.start(start + Duration::from_secs(60)));
        assert!(timer.cancel());
        assert!(timer.expire(start + Duration::from_secs(83)).is_none());
    }

    #[test]
    fn skips_overdue_door_release() {
        let start = Instant::now();
        let mut timer = Timer::default();
        assert!(timer.start(start));
        assert!(matches!(
            timer.expire(start + Duration::from_secs(27)),
            Some(Expiry::Stale)
        ));
        assert!(timer.pending.is_none());
    }

    #[test]
    fn dry_run_never_emits_a_real_door_command() {
        let profile = Profile {
            intercom: "abcdef123456".into(),
        };
        let command = profile.door_command(true);
        assert_eq!(command.get_program(), "/ufanet/ufanet-media");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["open", "/var/lib/ufanet", "abcdef123456", "--dry-run"]
        );
    }
}

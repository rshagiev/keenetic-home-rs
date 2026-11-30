use crate::{Error, layout::Role, mapping::Action};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, watch},
    time::{Instant, timeout},
};

type Update = watch::Receiver<Option<Arc<Value>>>;

pub struct Devices {
    aircon: Arc<Driver>,
    purifier: Arc<Driver>,
    exit: Arc<Driver>,
}

impl Devices {
    pub fn system() -> Self {
        let local = Path::new("/opt/homebridge/local-devices");
        Self::new(
            local.join("kn1012-aircon"),
            local.join("kn1012-purifier"),
            "/opt/homebridge/exit-scene/kn1012-exit-scene".into(),
        )
    }

    pub fn fixture(path: &Path) -> Self {
        Self::new(
            path.join("aircon"),
            path.join("purifier"),
            path.join("exit"),
        )
    }

    fn new(aircon: PathBuf, purifier: PathBuf, exit: PathBuf) -> Self {
        let input = |role, path| {
            Arc::new(Driver {
                role,
                path,
                cache: Mutex::new(None),
                exit: Mutex::new(None),
                updates: watch::channel(None).0,
            })
        };
        Self {
            aircon: input(Role::Aircon, aircon),
            purifier: input(Role::Purifier, purifier),
            exit: input(Role::Exit, exit),
        }
    }

    pub fn driver(&self, role: Role) -> Arc<Driver> {
        match role {
            Role::Aircon => self.aircon.clone(),
            Role::Purifier => self.purifier.clone(),
            Role::Exit => self.exit.clone(),
        }
    }

    pub async fn check(&self) -> Result<(), Error> {
        self.aircon.read().await?;
        self.purifier.read().await?;
        let status = timeout(
            Duration::from_secs(12),
            Command::new(&self.exit.path)
                .arg("check")
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status(),
        )
        .await??;
        if !status.success() {
            return Err("exit scene dry run failed".into());
        }
        Ok(())
    }
}

pub struct Driver {
    role: Role,
    path: PathBuf,
    cache: Mutex<Option<(Instant, Arc<Value>)>>,
    exit: Mutex<Option<ExitWorker>>,
    updates: watch::Sender<Option<Arc<Value>>>,
}

impl Driver {
    pub fn subscribe(&self) -> Update {
        self.updates.subscribe()
    }

    pub fn poll(self: &Arc<Self>) {
        if self.role == Role::Exit {
            return;
        }
        let driver = self.clone();
        tokio::spawn(async move {
            loop {
                let _ = driver.read().await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
    }

    pub async fn read(&self) -> Result<Arc<Value>, Error> {
        if self.role == Role::Exit {
            return Ok(self
                .updates
                .borrow()
                .clone()
                .unwrap_or_else(|| Arc::new(json!({"on":false}))));
        }
        let mut guard = self.cache.lock().await;
        if let Some((last, status)) = &*guard
            && last.elapsed() < Duration::from_secs(10)
        {
            return Ok(status.clone());
        }
        let status = self.request("status", None).await?;
        *guard = Some((Instant::now(), status.clone()));
        Ok(status)
    }

    pub async fn write(&self, action: Action) -> Result<(), Error> {
        let mut guard = self.cache.lock().await;
        let result = match action {
            Action::Purifier(action) => self.request(&action, None).await,
            Action::Aircon(changes) => self.request("set", Some(changes)).await,
            Action::Exit(on) => return self.set_exit(on).await,
        };
        match result {
            Ok(status) => {
                *guard = Some((Instant::now(), status));
                Ok(())
            }
            Err(error) => {
                *guard = None;
                Err(error)
            }
        }
    }

    async fn request(&self, action: &str, changes: Option<Value>) -> Result<Arc<Value>, Error> {
        let api = async {
            let mut child = Command::new(&self.path)
                .arg(action)
                .kill_on_drop(true)
                .stdin(if changes.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .spawn()?;
            if let Some(changes) = changes {
                let mut input = child
                    .stdin
                    .take()
                    .ok_or("could not open local device input")?;
                input.write_all(changes.to_string().as_bytes()).await?;
            }
            let response = child.wait_with_output().await?;
            if !response.status.success() {
                return Err("local device driver failed".into());
            }
            let output: Value = serde_json::from_slice(&response.stdout)?;
            let key = if self.role == Role::Purifier {
                "status"
            } else {
                "state"
            };
            let status = output
                .get(key)
                .filter(|status| output["ok"] == true && status.is_object())
                .ok_or("missing local device status")?
                .clone();
            Ok::<_, Error>(Arc::new(status))
        };
        let status = timeout(Duration::from_secs(11), api).await??;
        self.updates.send_if_modified(|latest| {
            if latest.as_ref() == Some(&status) {
                return false;
            }
            *latest = Some(status.clone());
            true
        });
        Ok(status)
    }

    async fn set_exit(&self, on: bool) -> Result<(), Error> {
        let mut process = self.exit.lock().await;
        if process
            .as_mut()
            .is_some_and(|worker| !matches!(worker.process.try_wait(), Ok(None)))
        {
            *process = None;
        }
        if process.is_none() {
            if !on {
                return Ok(());
            }
            *process = Some(ExitWorker::new(&self.path, self.updates.clone())?);
        }
        let result = process.as_mut().expect("exit worker exists").set(on).await;
        if result.is_err() {
            *process = None;
            self.updates
                .send_replace(Some(Arc::new(json!({"on":false}))));
        }
        result
    }
}

struct ExitWorker {
    process: Child,
    input: ChildStdin,
    ack: watch::Receiver<Option<u32>>,
    next: u32,
    reader: tokio::task::JoinHandle<()>,
}

impl Drop for ExitWorker {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl ExitWorker {
    fn new(path: &Path, updates: watch::Sender<Option<Arc<Value>>>) -> Result<Self, Error> {
        let mut process = Command::new(path)
            .arg("worker")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let input = process
            .stdin
            .take()
            .ok_or("exit worker input unavailable")?;
        let output = process
            .stdout
            .take()
            .ok_or("exit worker output unavailable")?;
        let (sender, ack) = watch::channel(None);
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(output).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Some((id, state)) = line.split_once(' ') else {
                    continue;
                };
                let Ok(id) = id.parse::<u32>() else { continue };
                let on = match state {
                    "on" => true,
                    "off" => false,
                    _ => continue,
                };
                updates.send_replace(Some(Arc::new(json!({"on":on}))));
                if id != 0 {
                    sender.send_replace(Some(id));
                }
            }
            updates.send_replace(Some(Arc::new(json!({"on":false}))));
        });
        Ok(Self {
            process,
            input,
            ack,
            next: 1,
            reader,
        })
    }

    async fn set(&mut self, on: bool) -> Result<(), Error> {
        let id = self.next;
        self.next = self.next.checked_add(1).unwrap_or(1);
        let request = format!("{id} {}\n", if on { "on" } else { "off" });
        timeout(Duration::from_secs(2), async {
            self.input.write_all(request.as_bytes()).await?;
            self.input.flush().await?;
            self.ack.wait_for(|value| *value == Some(id)).await?;
            Ok::<_, Error>(())
        })
        .await??;
        Ok(())
    }
}

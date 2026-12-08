//! A small pool of NAS connections shared by the FUSE threads.
//!
//! Once the NAS is found unreachable the pool is *offline*: every call fails immediately
//! (so browsing cached content never waits for network timeouts) until [`RemotePool::probe`],
//! called periodically by the daemon, manages to connect again.

use std::io;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::remote::{self, RemoteFs};

pub type Connector = Box<dyn Fn() -> anyhow::Result<Box<dyn RemoteFs>> + Send + Sync>;

/// Idle connections kept around for reuse.
const MAX_IDLE: usize = 3;

pub struct RemotePool {
    connect: Connector,
    idle: Mutex<Vec<Box<dyn RemoteFs>>>,
    online: AtomicBool,
    last_error: Mutex<Option<String>>,
}

impl RemotePool {
    pub fn new(connect: Connector) -> Self {
        Self {
            connect,
            idle: Mutex::new(Vec::new()),
            // Optimistic: the first access tries to connect.
            online: AtomicBool::new(true),
            last_error: Mutex::new(None),
        }
    }

    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::Relaxed)
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error.lock().unwrap().clone()
    }

    fn go_offline(&self, why: String) {
        if self.online.swap(false, Ordering::Relaxed) {
            tracing::info!("NAS unreachable: {why}");
        }
        *self.last_error.lock().unwrap() = Some(why);
        self.idle.lock().unwrap().clear();
    }

    /// Run `f` with a connection. `None` means the NAS is unreachable (now or already
    /// known to be); `Some(Err)` is an ordinary error for this operation.
    pub fn with<T>(
        &self,
        f: impl FnOnce(&mut dyn RemoteFs) -> io::Result<T>,
    ) -> Option<io::Result<T>> {
        if !self.is_online() {
            return None;
        }
        let conn = self.idle.lock().unwrap().pop();
        let mut conn = match conn {
            Some(c) => c,
            None => match (self.connect)() {
                Ok(c) => c,
                Err(e) => {
                    self.go_offline(format!("{e:#}"));
                    return None;
                }
            },
        };
        let result = f(conn.as_mut());
        if let Err(e) = &result
            && remote::is_connection_error(e)
        {
            self.go_offline(e.to_string());
            return None;
        }
        let mut idle = self.idle.lock().unwrap();
        if idle.len() < MAX_IDLE {
            idle.push(conn);
        }
        Some(result)
    }

    /// Try to (re)connect. Returns whether the NAS is reachable.
    pub fn probe(&self) -> bool {
        // A live idle connection proves nothing about the network, so always dial.
        match (self.connect)() {
            Ok(mut c) => {
                if let Err(e) = c.stat("/") {
                    self.go_offline(e.to_string());
                    return false;
                }
                let mut idle = self.idle.lock().unwrap();
                if idle.len() < MAX_IDLE {
                    idle.push(c);
                }
                *self.last_error.lock().unwrap() = None;
                if !self.online.swap(true, Ordering::Relaxed) {
                    tracing::info!("NAS reachable again");
                }
                true
            }
            Err(e) => {
                self.go_offline(format!("{e:#}"));
                false
            }
        }
    }
}

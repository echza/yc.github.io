//! Talks to the `sectora agent` helper, which holds the privileges.
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;

pub enum Msg {
    Event(Value),
    Exit,
}

pub struct Backend {
    stdin: RefCell<Option<ChildStdin>>,
    child: RefCell<Option<Child>>,
    next: Cell<u64>,
    generation: Cell<u32>,
    open: RefCell<HashMap<u64, async_channel::Sender<Msg>>>,
    pub root: Cell<bool>,
}

fn cli() -> std::path::PathBuf {
    if let Some(p) = std::env::var_os("SECTORA_BIN") {
        return p.into();
    }
    std::env::current_exe().ok().and_then(|p| Some(p.parent()?.join("sectora"))).filter(|p| p.exists()).unwrap_or_else(|| "sectora".into())
}

impl Backend {
    pub fn new() -> Rc<Backend> {
        Rc::new(Backend { stdin: RefCell::new(None), child: RefCell::new(None), next: Cell::new(1), generation: Cell::new(0), open: Default::default(), root: Cell::new(false) })
    }
    /// Starts the helper. With `elevate` the system asks for authentication once.
    pub async fn connect(self: &Rc<Self>, elevate: bool) -> Result<(), String> {
        let mut c = if elevate {
            let mut c = Command::new("pkexec");
            c.arg(cli());
            c
        } else {
            Command::new(cli())
        };
        let mut child = c.arg("agent").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().map_err(|e| format!("cannot start the helper: {e}"))?;
        let out = child.stdout.take().unwrap();
        let input = child.stdin.take();
        let (tx, rx) = async_channel::unbounded::<Value>();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines().map_while(|l| l.ok()) {
                if let Ok(v) = serde_json::from_str(&l) {
                    if tx.send_blocking(v).is_err() {
                        break;
                    }
                }
            }
        });
        match rx.recv().await {
            Ok(v) if v["ready"] == true => self.root.set(v["root"] == true),
            _ => {
                let _ = child.wait();
                return Err("administrator access was not granted".into());
            }
        }
        *self.stdin.borrow_mut() = input;
        *self.child.borrow_mut() = Some(child);
        self.generation.set(self.generation.get() + 1);
        let mine = self.generation.get();
        let me = self.clone();
        gtk::glib::spawn_future_local(async move {
            while let Ok(v) = rx.recv().await {
                let Some(id) = v["id"].as_u64() else { continue };
                if v.get("exit").is_some() {
                    if let Some(t) = me.open.borrow_mut().remove(&id) {
                        let _ = t.try_send(Msg::Exit);
                    }
                } else if let Some(t) = me.open.borrow().get(&id) {
                    let _ = t.try_send(Msg::Event(v["event"].clone()));
                }
            }
            // The helper ended; release everybody who still waits.
            // A replaced helper must not disturb its successor.
            if me.generation.get() == mine {
                me.open.borrow_mut().clear();
                *me.stdin.borrow_mut() = None;
            }
        });
        Ok(())
    }
    fn send(&self, v: Value) {
        if let Some(i) = self.stdin.borrow_mut().as_mut() {
            let _ = writeln!(i, "{v}");
        }
    }
    pub fn start(&self, args: &[String], password: Option<&str>) -> (u64, async_channel::Receiver<Msg>) {
        let id = self.next.replace(self.next.get() + 1);
        let (tx, rx) = async_channel::unbounded();
        if self.stdin.borrow().is_some() {
            self.open.borrow_mut().insert(id, tx);
        }
        self.send(json!({ "id": id, "args": args, "password": password }));
        (id, rx)
    }
    pub fn control(&self, id: u64, what: &str) {
        self.send(json!({ "id": id, "control": what }));
    }
    /// Runs a command to its end and returns its result.
    pub async fn call(&self, args: &[String], password: Option<&str>) -> Result<Value, String> {
        let (_, rx) = self.start(args, password);
        let mut r = Err("the helper is not running".to_string());
        while let Ok(m) = rx.recv().await {
            match m {
                Msg::Event(e) => match e["type"].as_str() {
                    Some("result") => r = Ok(e["data"].clone()),
                    Some("error") => r = Err(e["text"].as_str().unwrap_or("").into()),
                    _ => {}
                },
                Msg::Exit => break,
            }
        }
        r
    }
    pub fn shutdown(&self) {
        // Closing stdin makes the helper cancel its work, unmount and leave.
        self.stdin.borrow_mut().take();
        if let Some(mut c) = self.child.borrow_mut().take() {
            let _ = c.wait();
        }
    }
}

#[macro_export]
macro_rules! args {
    ($($x:expr),* $(,)?) => { vec![$(($x).to_string()),*] };
}

//! Scoped watches: one scope per connection, replaced whole by
//! each `*.watch`, over OS watchers shared and ref-counted across
//! connections. A module owns one [`Watches`] and decides through
//! [`Targets`] what its paths mean.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use bitplane_protocol::fs::WatchParams;
use bitplane_protocol::{Frame, Notification, RpcError};
use notify_debouncer_mini::notify::event::{AccessKind, AccessMode};
use notify_debouncer_mini::notify::{
    self, Event, EventHandler, EventKind, RecommendedWatcher, Watcher, WatcherKind,
};
use notify_debouncer_mini::{
    Config, DebounceEventHandler, DebounceEventResult, Debouncer, new_debouncer_opt,
};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::module::{Availability, BoxFuture, Call, Connection, Reply, absolute};

pub use notify_debouncer_mini::notify::RecursiveMode;

const DEBOUNCE: Duration = Duration::from_millis(250);

/// How often watched targets are checked for having vanished, for the
/// removals an OS watcher does not report.
const SWEEP: Duration = Duration::from_millis(1500);

/// A debounced OS watcher that reports changes but not reads.
pub fn debouncer(handler: impl DebounceEventHandler) -> notify::Result<Debouncer<ChangeWatcher>> {
    new_debouncer_opt(Config::default().with_timeout(DEBOUNCE), handler)
}

/// The OS watcher without reads: inotify reports every open, so the daemon's
/// own reads would wake the refresh that made them.
pub struct ChangeWatcher(RecommendedWatcher);

impl Watcher for ChangeWatcher {
    fn new<F: EventHandler>(mut handler: F, config: notify::Config) -> notify::Result<Self> {
        let changes = move |event: notify::Result<Event>| {
            if event.as_ref().map_or(true, is_change) {
                handler.handle_event(event);
            }
        };
        RecommendedWatcher::new(changes, config).map(Self)
    }

    fn watch(&mut self, path: &Path, mode: RecursiveMode) -> notify::Result<()> {
        self.0.watch(path, mode)
    }

    fn unwatch(&mut self, path: &Path) -> notify::Result<()> {
        self.0.unwatch(path)
    }

    fn kind() -> WatcherKind {
        RecommendedWatcher::kind()
    }
}

/// Closing a written file counts: inotify reports nothing else for a write
/// through a shared `mmap`.
fn is_change(event: &Event) -> bool {
    match event.kind {
        EventKind::Access(access) => access == AccessKind::Close(AccessMode::Write),
        _ => true,
    }
}

/// What a module's watched paths mean.
pub trait Targets: Send + 'static {
    /// What the module keeps per watched target.
    type State: Send;
    const CHANGED: &'static str;

    /// `None` when `path` can't be watched.
    fn resolve(&self, path: &str) -> Option<(Target, Self::State)>;

    fn is_gone(&self, key: &Path, state: &Self::State) -> bool;

    fn gone(&self, path: String) -> Value;

    /// The keys of the targets that `paths` changed.
    fn touched<'a>(
        &'a self,
        states: &'a HashMap<PathBuf, Self::State>,
        paths: &'a [PathBuf],
    ) -> BoxFuture<'a, Vec<PathBuf>>;

    /// Sends each target's state to its subscribers: `initial` to the ones
    /// just added, otherwise after a change.
    fn send<'a>(
        &'a self,
        states: &'a mut HashMap<PathBuf, Self::State>,
        targets: Vec<(PathBuf, Vec<Subscriber>)>,
        initial: bool,
    ) -> BoxFuture<'a, ()>;
}

/// A module's hub and the queue to the one task that applies its watches in
/// order with the OS events, so each connection sees its reply, then initial
/// state, then changes, and nothing after `gone`.
#[derive(Default)]
pub struct Watches {
    hub: OnceLock<Arc<Hub>>,
    requests: OnceLock<mpsc::UnboundedSender<WatchRequest>>,
}

struct WatchRequest {
    connection: Connection,
    reply: Reply,
    paths: Vec<String>,
    done: oneshot::Sender<()>,
}

/// What a client path resolved to: `key` identifies it across connections
/// and spellings, `watch` is what the OS watches for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub key: PathBuf,
    pub watch: Vec<(PathBuf, RecursiveMode)>,
}

/// Which file a path names. Tells a folder deleted and recreated between two
/// checks from the one that was watched; the birth time guards against the
/// inode number being reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    dev: u64,
    ino: u64,
    born: Option<SystemTime>,
}

impl Identity {
    pub fn of(path: &Path) -> Option<Identity> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Identity {
            dev: meta.dev(),
            ino: meta.ino(),
            born: meta.created().ok(),
        })
    }
}

/// One connection's interest in a target, under the path it used.
#[derive(Clone)]
pub struct Subscriber {
    connection: u64,
    pub path: String,
    frames: mpsc::UnboundedSender<Frame>,
}

struct Hub {
    state: Mutex<State>,
    debouncer: Mutex<Debouncer<ChangeWatcher>>,
    batches: Mutex<Option<mpsc::UnboundedReceiver<Vec<PathBuf>>>>,
}

#[derive(Default)]
struct State {
    connections: HashMap<u64, Scope>,
    targets: HashMap<PathBuf, Watched>,
    /// Each OS-watched path and how many targets need it.
    os: HashMap<PathBuf, usize>,
}

struct Scope {
    frames: mpsc::UnboundedSender<Frame>,
    /// Client path → target key.
    paths: BTreeMap<String, PathBuf>,
}

struct Watched {
    watch: Vec<(PathBuf, RecursiveMode)>,
    subscribers: BTreeSet<(u64, String)>,
}

impl Watches {
    pub fn probe(&self) -> Availability {
        match Hub::new() {
            Ok(hub) => {
                let _ = self.hub.set(hub);
                Availability::Available { info: None }
            }
            Err(error) => Availability::Unavailable {
                reason: format!("couldn't start a file watcher: {error}"),
            },
        }
    }

    pub fn start(&self, targets: impl Targets) {
        let hub = self.hub.get().expect("probed").clone();
        let batches = hub.batches().expect("started once");
        let (requests, receiver) = mpsc::unbounded_channel();
        let _ = self.requests.set(requests);
        let follower = Follower {
            targets,
            hub,
            states: HashMap::new(),
        };
        tokio::spawn(follower.run(receiver, batches));
    }

    /// Returns once the reply is sent.
    pub async fn watch(&self, call: &Call, params: WatchParams) -> Result<Value, RpcError> {
        for path in &params.paths {
            absolute(path)?;
        }
        let (done, finished) = oneshot::channel();
        let request = WatchRequest {
            connection: call.connection.clone(),
            reply: call.reply.clone(),
            paths: params.paths,
            done,
        };
        let requests = self.requests.get().expect("started");
        if requests.send(request).is_ok() {
            let _ = finished.await;
        }
        Ok(json!({}))
    }

    pub fn disconnect(&self, connection: u64) {
        if let Some(hub) = self.hub.get() {
            hub.disconnect(connection);
        }
    }
}

struct Follower<T: Targets> {
    targets: T,
    hub: Arc<Hub>,
    states: HashMap<PathBuf, T::State>,
}

impl<T: Targets> Follower<T> {
    async fn run(
        mut self,
        mut requests: mpsc::UnboundedReceiver<WatchRequest>,
        mut batches: mpsc::UnboundedReceiver<Vec<PathBuf>>,
    ) {
        let mut sweep = tokio::time::interval(SWEEP);
        loop {
            tokio::select! {
                request = requests.recv() => {
                    let Some(request) = request else { return };
                    self.watch(request).await;
                }
                batch = batches.recv() => {
                    let Some(paths) = batch else { return };
                    self.changed(&paths).await;
                }
                _ = sweep.tick() => self.sweep(),
            }
        }
    }

    async fn watch(&mut self, request: WatchRequest) {
        // A target replaced since it was resolved ends before anyone joins it.
        self.sweep();
        let paths: BTreeSet<String> = request.paths.into_iter().collect();
        let mut targets = Vec::new();
        let mut keys = HashMap::new();
        let mut gone = Vec::new();
        for path in paths {
            match self.targets.resolve(&path) {
                Some((target, state)) => {
                    keys.insert(path.clone(), target.key.clone());
                    self.states.entry(target.key.clone()).or_insert(state);
                    targets.push((path, target));
                }
                None => gone.push(path),
            }
        }
        let added = self.hub.replace(&request.connection, targets);
        self.forget_unwatched();
        request.reply.send(Ok(json!({})));
        let _ = request.done.send(());
        for path in gone {
            send(
                &request.connection.frames,
                T::CHANGED,
                self.targets.gone(path),
            );
        }
        let mut keyed: Vec<(PathBuf, Vec<Subscriber>)> = Vec::new();
        for subscriber in added {
            let key = keys[&subscriber.path].clone();
            match keyed.iter_mut().find(|(existing, _)| *existing == key) {
                Some((_, group)) => group.push(subscriber),
                None => keyed.push((key, vec![subscriber])),
            }
        }
        self.targets.send(&mut self.states, keyed, true).await;
    }

    async fn changed(&mut self, paths: &[PathBuf]) {
        let touched = self.targets.touched(&self.states, paths).await;
        let mut keyed = Vec::new();
        for key in touched {
            if self.targets.is_gone(&key, &self.states[&key]) {
                self.end(&key);
            } else {
                let subscribers = self.hub.subscribers(&key);
                if !subscribers.is_empty() {
                    keyed.push((key, subscribers));
                }
            }
        }
        self.targets.send(&mut self.states, keyed, false).await;
    }

    fn sweep(&mut self) {
        self.forget_unwatched();
        let gone: Vec<PathBuf> = self
            .states
            .iter()
            .filter(|(key, state)| self.targets.is_gone(key, state))
            .map(|(key, _)| key.clone())
            .collect();
        for key in gone {
            self.end(&key);
        }
    }

    fn end(&mut self, key: &Path) {
        for subscriber in self.hub.remove(key) {
            let gone = self.targets.gone(subscriber.path.clone());
            subscriber.send(T::CHANGED, gone);
        }
        self.states.remove(key);
    }

    /// Also drops what closed connections watched.
    fn forget_unwatched(&mut self) {
        let watched: BTreeSet<PathBuf> = self.hub.keys().into_iter().collect();
        self.states.retain(|key, _| watched.contains(key));
    }
}

impl Hub {
    fn new() -> Result<Arc<Hub>, String> {
        let (batches, receiver) = mpsc::unbounded_channel();
        let debouncer = debouncer(move |result: DebounceEventResult| {
            if let Ok(events) = result {
                let _ = batches.send(events.into_iter().map(|event| event.path).collect());
            }
        })
        .map_err(|error| error.to_string())?;
        let hub = Hub {
            state: Mutex::default(),
            debouncer: Mutex::new(debouncer),
            batches: Mutex::new(Some(receiver)),
        };
        Ok(Arc::new(hub))
    }

    /// The paths of each debounced batch of OS events; `Some` only the
    /// first time.
    fn batches(&self) -> Option<mpsc::UnboundedReceiver<Vec<PathBuf>>> {
        self.batches.lock().unwrap().take()
    }

    /// Makes `targets` the connection's whole scope and returns the
    /// subscribers new to it, which get the initial event.
    fn replace(&self, connection: &Connection, targets: Vec<(String, Target)>) -> Vec<Subscriber> {
        let mut state = self.state.lock().unwrap();
        let previous = state
            .connections
            .remove(&connection.id)
            .map(|scope| scope.paths)
            .unwrap_or_default();
        let wanted: BTreeMap<String, Target> = targets.into_iter().collect();

        let mut released = Vec::new();
        for (path, key) in &previous {
            if wanted.get(path).is_none_or(|target| target.key != *key) {
                released.extend(state.unsubscribe(connection.id, path, key));
            }
        }
        let mut added = Vec::new();
        let mut acquired = Vec::new();
        let mut paths = BTreeMap::new();
        for (path, target) in wanted {
            if previous.get(&path) != Some(&target.key) {
                acquired.extend(state.subscribe(connection.id, &path, &target));
                added.push(Subscriber {
                    connection: connection.id,
                    path: path.clone(),
                    frames: connection.frames.clone(),
                });
            }
            paths.insert(path, target.key);
        }
        if !paths.is_empty() {
            state.connections.insert(
                connection.id,
                Scope {
                    frames: connection.frames.clone(),
                    paths,
                },
            );
        }
        drop(state);
        self.apply(acquired, released);
        added
    }

    /// The connection closed: its scope goes.
    fn disconnect(&self, connection: u64) {
        let mut state = self.state.lock().unwrap();
        let Some(scope) = state.connections.remove(&connection) else {
            return;
        };
        let released: Vec<_> = scope
            .paths
            .iter()
            .flat_map(|(path, key)| state.unsubscribe(connection, path, key))
            .collect();
        drop(state);
        self.apply(Vec::new(), released);
    }

    /// Every watched target's key.
    fn keys(&self) -> Vec<PathBuf> {
        self.state.lock().unwrap().targets.keys().cloned().collect()
    }

    fn subscribers(&self, key: &Path) -> Vec<Subscriber> {
        let state = self.state.lock().unwrap();
        state.subscribers_of(key)
    }

    /// Takes `key` out of every scope, as when it is gone, and returns who
    /// was watching it.
    fn remove(&self, key: &Path) -> Vec<Subscriber> {
        let mut state = self.state.lock().unwrap();
        let subscribers = state.subscribers_of(key);
        let mut released = Vec::new();
        for subscriber in &subscribers {
            if let Some(scope) = state.connections.get_mut(&subscriber.connection) {
                scope.paths.remove(&subscriber.path);
                if scope.paths.is_empty() {
                    state.connections.remove(&subscriber.connection);
                }
            }
            released.extend(state.unsubscribe(subscriber.connection, &subscriber.path, key));
        }
        drop(state);
        self.apply(Vec::new(), released);
        subscribers
    }

    fn apply(&self, acquired: Vec<(PathBuf, RecursiveMode)>, released: Vec<PathBuf>) {
        let mut debouncer = self.debouncer.lock().unwrap();
        let watcher = debouncer.watcher();
        for path in released {
            let _ = watcher.unwatch(&path);
        }
        for (path, depth) in acquired {
            if let Err(error) = watcher.watch(&path, depth) {
                tracing::debug!(path = %path.display(), %error, "couldn't watch");
            }
        }
    }
}

impl Subscriber {
    pub fn id(&self) -> (u64, String) {
        (self.connection, self.path.clone())
    }

    /// Sends `method` to this subscriber's connection only.
    pub fn send(&self, method: &str, params: impl Serialize) {
        send(&self.frames, method, params);
    }
}

/// Sends an event to one connection.
pub fn send(frames: &mpsc::UnboundedSender<Frame>, method: &str, params: impl Serialize) {
    let params = serde_json::to_value(params).expect("protocol events serialize");
    let bytes = serde_json::to_vec(&Notification::new(method, Some(params)))
        .expect("protocol events serialize");
    let _ = frames.send(Frame::Json(bytes));
}

impl State {
    /// The OS paths that became watched.
    fn subscribe(
        &mut self,
        connection: u64,
        path: &str,
        target: &Target,
    ) -> Vec<(PathBuf, RecursiveMode)> {
        let watched = self
            .targets
            .entry(target.key.clone())
            .or_insert_with(|| Watched {
                watch: target.watch.clone(),
                subscribers: BTreeSet::new(),
            });
        let first = watched.subscribers.is_empty();
        watched.subscribers.insert((connection, path.to_string()));
        if !first {
            return Vec::new();
        }
        let watch = watched.watch.clone();
        watch
            .into_iter()
            .filter(|(os_path, _)| {
                let count = self.os.entry(os_path.clone()).or_default();
                *count += 1;
                *count == 1
            })
            .collect()
    }

    /// The OS paths no longer needed.
    fn unsubscribe(&mut self, connection: u64, path: &str, key: &Path) -> Vec<PathBuf> {
        let Some(watched) = self.targets.get_mut(key) else {
            return Vec::new();
        };
        watched.subscribers.remove(&(connection, path.to_string()));
        if !watched.subscribers.is_empty() {
            return Vec::new();
        }
        let watched = self.targets.remove(key).expect("looked up above");
        watched
            .watch
            .into_iter()
            .filter_map(|(os_path, _)| {
                let count = self.os.get_mut(&os_path)?;
                *count -= 1;
                (*count == 0).then(|| {
                    self.os.remove(&os_path);
                    os_path
                })
            })
            .collect()
    }

    fn subscribers_of(&self, key: &Path) -> Vec<Subscriber> {
        let Some(watched) = self.targets.get(key) else {
            return Vec::new();
        };
        watched
            .subscribers
            .iter()
            .filter_map(|(connection, path)| {
                let scope = self.connections.get(connection)?;
                Some(Subscriber {
                    connection: *connection,
                    path: path.clone(),
                    frames: scope.frames.clone(),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(key: &str) -> Target {
        Target {
            key: key.into(),
            watch: vec![(key.into(), RecursiveMode::NonRecursive)],
        }
    }

    #[test]
    fn connections_and_spellings_share_one_os_watch() {
        let mut state = State::default();
        let a = folder("/p/a");

        assert_eq!(
            state.subscribe(1, "/p/a", &a),
            [(PathBuf::from("/p/a"), RecursiveMode::NonRecursive)]
        );
        assert_eq!(state.subscribe(2, "/p/a", &a), []);
        assert_eq!(state.subscribe(2, "/p/x/../a", &a), []);
        assert_eq!(state.os[Path::new("/p/a")], 1);

        assert_eq!(state.unsubscribe(1, "/p/a", &a.key), Vec::<PathBuf>::new());
        assert_eq!(state.unsubscribe(2, "/p/a", &a.key), Vec::<PathBuf>::new());
        assert_eq!(
            state.unsubscribe(2, "/p/x/../a", &a.key),
            [PathBuf::from("/p/a")]
        );
        assert!(state.os.is_empty() && state.targets.is_empty());
    }

    #[test]
    fn targets_sharing_an_os_path_release_it_with_the_last() {
        let mut state = State::default();
        let shared = (PathBuf::from("/p/.git"), RecursiveMode::Recursive);
        let web = Target {
            key: "/p/web".into(),
            watch: vec![("/p/web".into(), RecursiveMode::Recursive), shared.clone()],
        };
        let api = Target {
            key: "/p/api".into(),
            watch: vec![("/p/api".into(), RecursiveMode::Recursive), shared.clone()],
        };

        assert_eq!(state.subscribe(1, "/p/web", &web).len(), 2);
        assert_eq!(
            state.subscribe(2, "/p/api", &api),
            [(PathBuf::from("/p/api"), RecursiveMode::Recursive)]
        );

        assert_eq!(
            state.unsubscribe(1, "/p/web", &web.key),
            [PathBuf::from("/p/web")]
        );
        assert_eq!(
            state.unsubscribe(2, "/p/api", &api.key),
            [PathBuf::from("/p/api"), shared.0]
        );
    }
}

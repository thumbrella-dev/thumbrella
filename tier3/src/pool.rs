//! Opt-in hot pool for single-use renderer processes.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::env_check::EnvReport;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Tool {
    Blender,
    Office,
    Browser,
}

impl Tool {
    fn from_name(name: &str) -> Result<Self, String> {
        match name {
            "blender" => Ok(Self::Blender),
            "soffice" if cfg!(target_os = "linux") => Ok(Self::Office),
            "soffice" => Err("soffice hot pool is only supported on Linux".into()),
            "playwright-cli" => Ok(Self::Browser),
            _ => Err(format!(
                "unsupported hot pool tool '{name}' (supported: blender, soffice, playwright-cli)"
            )),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Blender => "blender",
            Self::Office => "soffice",
            Self::Browser => "playwright-cli",
        }
    }

    fn backend(self) -> &'static str {
        match self {
            Self::Blender => "blender",
            Self::Office => "soffice",
            Self::Browser => crate::html::HANDLER_NAME,
        }
    }
}

#[derive(Debug, Default)]
pub struct Config(BTreeMap<Tool, usize>);

impl Config {
    pub fn from_env() -> Result<Self, String> {
        match std::env::var("TBR_POOL") {
            Ok(raw) => Self::parse(&raw),
            Err(std::env::VarError::NotPresent) => Ok(Self::default()),
            Err(error) => Err(format!("TBR_POOL: {error}")),
        }
    }

    fn parse(raw: &str) -> Result<Self, String> {
        let mut tools = BTreeMap::new();
        if raw.trim().is_empty() {
            return Ok(Self(tools));
        }
        for part in raw.split(',') {
            let part = part.trim();
            let (count, name) = match part.split_once('*') {
                Some((count, name)) => {
                    let count = count.trim();
                    if count.is_empty() || !count.bytes().all(|c| c.is_ascii_digit()) {
                        return Err(format!("TBR_POOL: invalid multiplier in '{part}' (use a positive integer)"));
                    }
                    let count = count.parse::<usize>().ok().filter(|n| *n > 0)
                        .ok_or_else(|| format!("TBR_POOL: invalid multiplier in '{part}' (use a positive integer)"))?;
                    (count, name.trim())
                }
                None => (1, part),
            };
            if name.is_empty() {
                return Err(format!("TBR_POOL: missing tool in '{part}'"));
            }
            let name = name.to_ascii_lowercase();
            let tool = Tool::from_name(&name).map_err(|e| format!("TBR_POOL: {e}"))?;
            let entry = tools.entry(tool).or_insert(0usize);
            *entry = entry.checked_add(count).ok_or_else(|| format!("TBR_POOL: multiplier for '{name}' is too large"))?;
        }
        Ok(Self(tools))
    }

    /// Missing tools are ignored at runtime, but are errors for `check`.
    pub fn missing(&self, report: &EnvReport) -> Vec<String> {
        self.0.keys().filter(|tool| {
            !report.backends.get(tool.backend()).is_some_and(|backend| backend.available)
        }).map(|tool| format!("TBR_POOL: {} is unavailable (not found by probing)", tool.name())).collect()
    }

    pub fn entries(&self) -> Vec<(String, usize)> {
        self.0.iter().map(|(tool, count)| (tool.name().to_string(), *count)).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub(crate) trait Process: Send {
    fn ready(&mut self) -> Result<(), String>;
    fn alive(&mut self) -> bool;
}

pub(crate) enum Worker {
    Blender(crate::renderer::BlenderWorker),
    Office(crate::office::OfficeWorker),
    Browser(crate::html::BrowserSession),
}

impl Worker {
    pub(crate) fn into_blender(self) -> crate::renderer::BlenderWorker {
        match self { Self::Blender(worker) => worker, _ => unreachable!() }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn into_office(self) -> crate::office::OfficeWorker {
        match self { Self::Office(worker) => worker, _ => unreachable!() }
    }

    pub(crate) fn into_browser(self) -> crate::html::BrowserSession {
        match self { Self::Browser(worker) => worker, _ => unreachable!() }
    }
}

impl Process for Worker {
    fn ready(&mut self) -> Result<(), String> {
        match self {
            Self::Blender(worker) => worker.wait_ready(),
            Self::Office(worker) => worker.wait_ready(),
            Self::Browser(_) => Ok(()),
        }
    }

    fn alive(&mut self) -> bool {
        match self {
            Self::Blender(worker) => worker.is_alive(),
            Self::Office(worker) => worker.is_alive(),
            Self::Browser(worker) => worker.is_alive(),
        }
    }
}

struct Slot<W> {
    worker: Option<W>,
    starting: bool,
    held: bool,
}

struct State<W> {
    tools: BTreeMap<Tool, Vec<Arc<Mutex<Slot<W>>>>>,
    closed: bool,
    initial: bool,
    initial_started: bool,
    active: usize,
    starting: usize,
    epoch: u64,
}

struct Pool<W: Process> {
    state: Arc<Mutex<State<W>>>,
    changed: Arc<Condvar>,
    start: Arc<dyn Fn(Tool) -> Result<W, String> + Send + Sync>,
}

impl<W: Process + 'static> Pool<W> {
    fn new(
        config: &Config,
        available: impl Fn(Tool) -> bool,
        start: impl Fn(Tool) -> Result<W, String> + Send + Sync + 'static,
    ) -> Self {
        let mut tools = BTreeMap::new();
        for (&tool, &count) in &config.0 {
            if available(tool) {
                tools.insert(tool, (0..count).map(|_| Arc::new(Mutex::new(Slot {
                    worker: None, starting: false, held: false,
                }))).collect());
            }
        }
        let initial = !tools.is_empty();
        Self {
            state: Arc::new(Mutex::new(State {
                tools, closed: false, initial, initial_started: false, active: 0, starting: 0, epoch: 0,
            })),
            changed: Arc::new(Condvar::new()),
            start: Arc::new(start),
        }
    }

    fn start_slot(&self, tool: Tool, slot: &Arc<Mutex<Slot<W>>>) {
        self.start_slot_if(tool, slot, false);
    }

    fn start_slot_if(&self, tool: Tool, slot: &Arc<Mutex<Slot<W>>>, quiet: bool) -> bool {
        {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return true;
            }
            if quiet && (state.active > 0 || state.starting > 0) {
                return false;
            }
            let mut slot = slot.lock().unwrap();
            if slot.starting || slot.worker.is_some() || (quiet && slot.held) {
                return true;
            }
            slot.starting = true;
            state.starting += 1;
            state.epoch += 1;
            self.changed.notify_all();
        }
        let state = self.state.clone();
        let changed = self.changed.clone();
        let slot = slot.clone();
        let start = self.start.clone();
        std::thread::spawn(move || {
            let result = start(tool).and_then(|mut worker| worker.ready().map(|()| worker));
            let mut state = state.lock().unwrap();
            state.starting -= 1;
            let mut slot = slot.lock().unwrap();
            slot.starting = false;
            if state.closed {
                changed.notify_all();
                return;
            }
            match result {
                Ok(worker) => slot.worker = Some(worker),
                Err(error) => {
                    tier1::ux::get().warn_message(&format!("{} hot pool startup failed: {error}", tool.name()));
                }
            }
            changed.notify_all();
        });
        true
    }

    fn initial(self: &Arc<Self>, delay: Duration, spacing: Duration) {
        let mut state = self.state.lock().unwrap();
        if !state.initial || state.initial_started || state.closed {
            return;
        }
        state.initial_started = true;
        let mut slots = Vec::new();
        let max = state.tools.values().map(Vec::len).max().unwrap_or(0);
        for index in 0..max {
            for (&tool, tool_slots) in &state.tools {
                if let Some(slot) = tool_slots.get(index) {
                    slots.push((tool, slot.clone()));
                }
            }
        }
        drop(state);
        let pool = self.clone();
        std::thread::spawn(move || {
            for (index, (tool, slot)) in slots.into_iter().enumerate() {
                if !pool.wait_for_quiet(if index == 0 { delay } else { spacing }) {
                    return;
                }
                while !pool.start_slot_if(tool, &slot, true) {
                    if !pool.wait_for_quiet(spacing) {
                        return;
                    }
                }
                pool.wait_for_startups();
            }
            let mut state = pool.state.lock().unwrap();
            state.initial = false;
            pool.changed.notify_all();
        });
    }

    fn wait_for_quiet(&self, delay: Duration) -> bool {
        let mut state = self.state.lock().unwrap();
        let mut epoch = state.epoch;
        let mut deadline = Instant::now() + delay;
        loop {
            if state.closed {
                return false;
            }
            if epoch != state.epoch {
                epoch = state.epoch;
                deadline = Instant::now() + delay;
            }
            if state.active > 0 || state.starting > 0 {
                state = self.changed.wait(state).unwrap();
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return true;
            }
            state = self.changed.wait_timeout(state, remaining).unwrap().0;
        }
    }

    fn wait_for_startups(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.closed && state.starting > 0 {
            state = self.changed.wait(state).unwrap();
        }
    }

    fn enter(self: &Arc<Self>) -> RequestGuard<W> {
        let mut state = self.state.lock().unwrap();
        state.active += 1;
        state.epoch += 1;
        self.changed.notify_all();
        RequestGuard { pool: self.clone() }
    }

    fn acquire(self: &Arc<Self>, tool: Tool) -> Option<Lease<W>> {
        let slots = self.state.lock().unwrap().tools.get(&tool)?.clone();
        for slot in &slots {
            let mut state = slot.lock().unwrap();
            if state.held || state.worker.is_none() {
                continue;
            }
            if !state.worker.as_mut().unwrap().alive() {
                state.worker.take();
                continue;
            }
            let worker = state.worker.take();
            state.held = true;
            drop(state);
            self.start_slot(tool, slot);
            return Some(Lease { pool: self.clone(), slot: slot.clone(), worker });
        }
        if self.state.lock().unwrap().initial {
            return None;
        }
        for slot in &slots {
            let state = slot.lock().unwrap();
            if !state.held && !state.starting && state.worker.is_none() {
                drop(state);
                self.start_slot(tool, slot);
            }
        }
        None
    }

    fn configured(&self, tool: Tool) -> bool {
        self.state.lock().unwrap().tools.contains_key(&tool)
    }

    fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        for slot in state.tools.values().flatten() {
            let mut slot = slot.lock().unwrap();
            slot.worker.take();
        }
        self.changed.notify_all();
    }
}

pub(crate) struct Lease<W: Process> {
    pool: Arc<Pool<W>>,
    slot: Arc<Mutex<Slot<W>>>,
    worker: Option<W>,
}

impl<W: Process + 'static> Lease<W> {
    pub(crate) fn take(&mut self) -> Option<W> {
        self.worker.take()
    }
}

impl<W: Process> Drop for Lease<W> {
    fn drop(&mut self) {
        self.worker.take();
        let mut slot = self.slot.lock().unwrap();
        slot.held = false;
        self.pool.changed.notify_all();
    }
}

pub(crate) struct RequestGuard<W: Process> {
    pool: Arc<Pool<W>>,
}

impl<W: Process> Drop for RequestGuard<W> {
    fn drop(&mut self) {
        let mut state = self.pool.state.lock().unwrap();
        state.active -= 1;
        state.epoch += 1;
        self.pool.changed.notify_all();
    }
}

static POOL: OnceLock<Arc<Pool<Worker>>> = OnceLock::new();
const INITIAL_DELAY: Duration = Duration::from_millis(500);

pub fn configure(config: &Config, report: &EnvReport) {
    if config.0.is_empty() {
        return;
    }
    tier1::ux::init();
    let _ = POOL.get_or_init(|| Arc::new(Pool::new(
        config,
        |tool| report.backends.get(tool.backend()).is_some_and(|backend| backend.available),
        |tool| match tool {
            Tool::Blender => crate::renderer::BlenderWorker::start_pooled().map(Worker::Blender),
            Tool::Office => crate::office::OfficeWorker::start_pooled().map(Worker::Office),
            Tool::Browser => crate::html::BrowserSession::start_pooled().map(Worker::Browser),
        },
    )));
}

/// Begin filling after the HTTP listener is ready.  The fill is deliberately
/// separate from replacements, which remain immediate once a worker is taken.
pub fn start_initial() {
    if let Some(pool) = POOL.get() {
        pool.initial(INITIAL_DELAY, INITIAL_DELAY);
    }
}

pub fn shutdown() {
    if let Some(pool) = POOL.get() {
        pool.shutdown();
    }
}

pub(crate) fn acquire(tool: Tool) -> Option<Lease<Worker>> {
    POOL.get()?.acquire(tool)
}

pub(crate) fn configured(tool: Tool) -> bool {
    POOL.get().is_some_and(|pool| pool.configured(tool))
}

pub(crate) fn request_active() -> Option<RequestGuard<Worker>> {
    POOL.get().map(|pool| pool.enter())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::{Duration, Instant};

    struct FakeWorker {
        id: usize,
        ready: Receiver<()>,
        alive: Arc<AtomicBool>,
    }

    impl Process for FakeWorker {
        fn ready(&mut self) -> Result<(), String> {
            self.ready.recv().map_err(|error| error.to_string())
        }
        fn alive(&mut self) -> bool {
            self.alive.load(Ordering::SeqCst)
        }
    }

    fn fake_pool(count: usize) -> (Arc<Pool<FakeWorker>>, Receiver<(usize, Sender<()>)>, Arc<AtomicUsize>) {
        fake_pool_with_timing(count, Duration::ZERO, Duration::ZERO)
    }

    fn fake_pool_with_timing(
        count: usize, delay: Duration, spacing: Duration,
    ) -> (Arc<Pool<FakeWorker>>, Receiver<(usize, Sender<()>)>, Arc<AtomicUsize>) {
        tier1::ux::init();
        let (events, incoming) = channel();
        let counter = Arc::new(AtomicUsize::new(0));
        let pool = Arc::new(Pool::new(
            &Config::parse(&format!("{count}*blender")).unwrap(),
            |_| true,
            {
                let counter = counter.clone();
                move |_| {
                    let id = counter.fetch_add(1, Ordering::SeqCst);
                    let (ready, wait) = channel();
                    events.send((id, ready)).unwrap();
                    Ok(FakeWorker { id, ready: wait, alive: Arc::new(AtomicBool::new(true)) })
                }
            },
        ));
        pool.initial(delay, spacing);
        (pool, incoming, counter)
    }

    fn event(incoming: &Receiver<(usize, Sender<()>)>) -> (usize, Sender<()>) {
        incoming.recv_timeout(Duration::from_secs(3)).unwrap()
    }

    fn wait_ready(pool: &Pool<FakeWorker>, index: usize) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let slot = pool.state.lock().unwrap().tools[&Tool::Blender][index].clone();
            if slot.lock().unwrap().worker.is_some() {
                return;
            }
            assert!(Instant::now() < deadline, "worker did not become ready");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(target_os = "linux")]
    fn wait_worker(pool: &Pool<Worker>, tool: Tool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let slots = pool.state.lock().unwrap().tools[&tool].clone();
            if slots[0].lock().unwrap().worker.is_some() {
                return;
            }
            assert!(Instant::now() < deadline, "real worker did not become ready");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_initial(pool: &Pool<FakeWorker>) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if !pool.state.lock().unwrap().initial {
                return;
            }
            assert!(Instant::now() < deadline, "initial pool fill did not complete");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn initial_fill_delays_and_serializes_processes_round_robin() {
        tier1::ux::init();
        let (events, incoming) = channel();
        let pool = Arc::new(Pool::new(
            &Config(BTreeMap::from([(Tool::Blender, 1), (Tool::Office, 2), (Tool::Browser, 1)])),
            |_| true,
            move |tool| {
                let (ready, wait) = channel();
                events.send((tool, ready)).unwrap();
                Ok(FakeWorker { id: 0, ready: wait, alive: Arc::new(AtomicBool::new(true)) })
            },
        ));
        pool.initial(Duration::from_millis(150), Duration::from_millis(150));
        assert!(incoming.recv_timeout(Duration::from_millis(80)).is_err());
        let (tool, ready) = incoming.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(tool, Tool::Blender);
        assert!(incoming.recv_timeout(Duration::from_millis(80)).is_err());
        ready.send(()).unwrap();
        assert!(incoming.recv_timeout(Duration::from_millis(80)).is_err());
        for expected in [Tool::Office, Tool::Browser, Tool::Office] {
            let (tool, ready) = incoming.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(tool, expected);
            assert!(incoming.recv_timeout(Duration::from_millis(80)).is_err());
            ready.send(()).unwrap();
            if expected == Tool::Office {
                assert!(incoming.recv_timeout(Duration::from_millis(80)).is_err());
            }
        }
        wait_initial(&pool);
        pool.shutdown();
    }

    #[test]
    fn initial_fill_waits_for_active_requests_and_replacements_are_immediate() {
        let (pool, incoming, _) = fake_pool_with_timing(2, Duration::from_millis(100), Duration::from_millis(200));
        let request = pool.enter();
        assert!(incoming.recv_timeout(Duration::from_millis(180)).is_err());
        drop(request);
        let (first, ready) = event(&incoming);
        assert_eq!(first, 0);
        ready.send(()).unwrap();
        wait_ready(&pool, 0);
        let lease = pool.acquire(Tool::Blender).unwrap();
        let (replacement, ready_replacement) = incoming.recv_timeout(Duration::from_millis(100)).unwrap();
        assert_eq!(replacement, 1);
        let request = pool.enter();
        ready_replacement.send(()).unwrap();
        assert!(incoming.recv_timeout(Duration::from_millis(270)).is_err());
        drop(request);
        let (second, ready) = event(&incoming);
        assert_eq!(second, 2);
        ready.send(()).unwrap();
        wait_ready(&pool, 1);
        wait_initial(&pool);
        drop(lease);
        pool.shutdown();
    }

    #[test]
    fn parses_pool_tools_and_multipliers() {
        assert_eq!(Config::parse("").unwrap().entries(), Vec::new());
        assert_eq!(Config::parse("blender,playwright-cli,blender").unwrap().entries(),
            vec![("blender".into(), 2), ("playwright-cli".into(), 1)]);
        if cfg!(target_os = "linux") {
            assert_eq!(Config::parse("2*soffice,blender,playwright-cli,blender").unwrap().entries(),
                vec![("blender".into(), 2), ("soffice".into(), 2), ("playwright-cli".into(), 1)]);
        } else {
            assert_eq!(Config::parse("soffice").unwrap_err(), "TBR_POOL: soffice hot pool is only supported on Linux");
        }
        for raw in ["f3d", "nope", "0*blender", "-1*blender", "2**blender", "blender,", "*blender"] {
            assert!(Config::parse(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn fallback_is_immediate_and_replacement_waits_for_the_request() {
        let (pool, incoming, counter) = fake_pool(1);
        let (first, ready) = event(&incoming);
        assert_eq!(first, 0);
        assert!(pool.acquire(Tool::Blender).is_none());
        assert!(pool.acquire(Tool::Browser).is_none());
        ready.send(()).unwrap();
        wait_ready(&pool, 0);
        let mut lease = pool.acquire(Tool::Blender).unwrap();
        let worker = lease.take().unwrap();
        let (replacement, ready) = event(&incoming);
        assert_eq!(replacement, 1);
        assert!(pool.acquire(Tool::Blender).is_none());
        ready.send(()).unwrap();
        wait_ready(&pool, 0);
        assert!(pool.acquire(Tool::Blender).is_none(), "replacement became available during the request");
        drop(worker);
        assert!(pool.acquire(Tool::Blender).is_none(), "the lease still owns the request");
        drop(lease);
        let mut lease = pool.acquire(Tool::Blender).unwrap();
        assert_eq!(lease.take().unwrap().id, 1);
        let (id, ready) = event(&incoming);
        assert_eq!(id, 2);
        ready.send(()).unwrap();
        assert_eq!(counter.load(Ordering::SeqCst), 3);
        drop(lease);
        pool.shutdown();
    }

    #[test]
    fn multiple_slots_can_serve_a_burst_and_missing_tools_do_not_start() {
        let (pool, incoming, _) = fake_pool(2);
        let first = event(&incoming);
        assert_eq!(first.0, 0);
        first.1.send(()).unwrap();
        let second = event(&incoming);
        assert_eq!(second.0, 1);
        second.1.send(()).unwrap();
        wait_ready(&pool, 0);
        wait_ready(&pool, 1);
        let one = pool.acquire(Tool::Blender).unwrap();
        let two = pool.acquire(Tool::Blender).unwrap();
        assert!(pool.acquire(Tool::Blender).is_none());
        let one_replacement = event(&incoming);
        let two_replacement = event(&incoming);
        assert_eq!(one_replacement.0.min(two_replacement.0), 2);
        assert_eq!(one_replacement.0.max(two_replacement.0), 3);
        one_replacement.1.send(()).unwrap();
        two_replacement.1.send(()).unwrap();
        drop(one);
        drop(two);
        pool.shutdown();

        let config = Config::parse("blender").unwrap();
        let pool = Arc::new(Pool::new(&config, |_| false, |_| -> Result<FakeWorker, String> {
            panic!("unavailable tool must not start")
        }));
        assert!(pool.acquire(Tool::Blender).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn office_pool_replaces_a_single_use_worker() {
        if std::process::Command::new("soffice").arg("--version").output().is_err() {
            return;
        }
        tier1::ux::init();
        let pool = Arc::new(Pool::new(
            &Config::parse("soffice").unwrap(),
            |_| true,
            |_| crate::office::OfficeWorker::start_pooled().map(Worker::Office),
        ));
        pool.initial(Duration::ZERO, Duration::ZERO);
        wait_worker(&pool, Tool::Office);
        let mut lease = pool.acquire(Tool::Office).unwrap();
        let mut worker = lease.take().unwrap().into_office();
        let arena = crate::scratch::ScratchArena::new(1024 * 1024).unwrap();
        let input = arena.stage_bytes(b"Pool integration test\n", "document.txt").unwrap();
        assert!(worker.convert(&arena, &input, Instant::now() + Duration::from_secs(30)).is_ok());
        drop(worker);
        wait_worker(&pool, Tool::Office);
        assert!(pool.acquire(Tool::Office).is_none());
        drop(lease);
        let replacement = pool.acquire(Tool::Office).unwrap();
        drop(replacement);
        pool.shutdown();
    }
}

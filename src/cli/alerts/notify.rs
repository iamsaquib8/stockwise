//! The queue between what happened and the targets. Sending never blocks, repeats are limited
//! and counted, and a failing target is reported once.

use super::deliver::{self, Address, Target};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use stockwise_bus::{Kind, Notice, notice};
use stockwise_venues::{SecretBackend, is_real};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

/// Something that repeats is told at most this often.
const WINDOW: Duration = Duration::from_secs(60);
/// Once a day is enough to hear that the day's loss limit is reached.
const DAY: Duration = Duration::from_secs(86_400);
/// No more than this many messages in a [`WINDOW`], whatever they are about.
const BURST: usize = 30;
/// How long a command that ends waits for deliveries already started.
const FINISH: Duration = Duration::from_secs(6);

/// A message and where it goes.
type Message = (Notice, Vec<Target>);

/// Where the saved address of a target is looked up. Runs off the trading path: a keychain may
/// ask the user first.
pub(crate) type Resolve = Box<dyn FnMut(Target) -> Result<Address, String> + Send>;

/// The keyring entry of `target`.
pub(crate) fn account(target: Target) -> String {
    format!("alert:{}", target.name())
}

pub(crate) fn variable(target: Target) -> String {
    format!("STOCKWISE_ALERT_{}", target.name().to_ascii_uppercase())
}

/// The environment, else `from_config` (the webhook's setting), else the keyring.
pub(crate) fn lookup(
    target: Target,
    from_env: Option<String>,
    from_config: Option<String>,
    store: &dyn SecretBackend,
) -> Result<Address, String> {
    if target == Target::Desktop {
        return Ok(Address::Desktop);
    }
    let name = target.name();
    let saved = match from_env.or(from_config).filter(|s| is_real(s)) {
        Some(saved) => Some(saved),
        None => store
            .get(&account(target))
            .map_err(|e| format!("cannot read the {name} address: {e}"))?,
    };
    let Some(saved) = saved else {
        return Err(format!(
            "no {name} address is saved; run `stockwise alert set {name}` or set {}",
            variable(target)
        ));
    };
    deliver::address(target, &saved)
}

/// What the same thing again looks like.
fn key(notice: &Notice) -> String {
    let subject = &notice.subject;
    let field = |name| notice.field(name).unwrap_or_default();
    match notice.kind {
        Kind::ConnectionLost | Kind::ConnectionBack => format!("connection:{subject}"),
        Kind::OrderBlocked => format!("blocked:{subject}:{}", field("rule")),
        Kind::DailyLoss => format!("daily:{subject}:{}", field("day")),
        Kind::KillSwitch => "kill".into(),
        Kind::Alert => format!("alert:{subject}:{}", field("condition")),
        Kind::OrderFilled
        | Kind::OrderPartlyFilled
        | Kind::OrderRefused
        | Kind::OrderCancelled
        | Kind::Test => format!(
            "{}:{subject}:{}:{}",
            notice.kind.name(),
            field("order_id"),
            notice.message
        ),
    }
}

#[derive(Default)]
struct Slot {
    until: Option<Instant>,
    held: Option<Message>,
    repeats: usize,
}

/// Which messages go out now. A repeat within its window waits for the end of it, so the last
/// word is always the current one.
#[derive(Default)]
pub(crate) struct Limiter {
    slots: BTreeMap<String, Slot>,
    sent: VecDeque<Instant>,
    over: usize,
}

fn note(mut message: Message, left_out: usize) -> Message {
    if left_out > 0 {
        message
            .0
            .message
            .push_str(&format!(" ({left_out} more like this left out)"));
        message.0 = message.0.with("left_out", left_out);
    }
    message
}

impl Limiter {
    fn burst(&mut self, message: Message, now: Instant) -> Option<Message> {
        while self.sent.front().is_some_and(|at| now - *at >= WINDOW) {
            self.sent.pop_front();
        }
        if self.sent.len() >= BURST {
            self.over += 1;
            return None;
        }
        self.sent.push_back(now);
        let mut message = message;
        let over = std::mem::take(&mut self.over);
        if over > 0 {
            message.0.message.push_str(&format!(
                " ({over} other alerts left out: too many at once)"
            ));
        }
        Some(message)
    }

    pub(crate) fn admit(&mut self, message: Message, now: Instant) -> Option<Message> {
        let window = if message.0.kind == Kind::DailyLoss {
            DAY
        } else {
            WINDOW
        };
        let slot = self.slots.entry(key(&message.0)).or_default();
        if slot.until.is_some_and(|until| now < until) {
            // The same day's loss again says nothing new.
            if message.0.kind != Kind::DailyLoss {
                slot.repeats += 1;
                slot.held = Some(message);
            }
            return None;
        }
        slot.until = Some(now + window);
        self.burst(message, now)
    }

    /// When a held message is next due.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        let held = self.slots.values().filter(|s| s.held.is_some());
        held.filter_map(|s| s.until).min()
    }

    /// The held messages whose window is over, or all of them when the program ends.
    pub(crate) fn due(&mut self, now: Instant, ending: bool) -> Vec<Message> {
        let mut out = Vec::new();
        for slot in self.slots.values_mut() {
            if !ending && slot.until.is_some_and(|until| now < until) {
                continue;
            }
            let Some(message) = slot.held.take() else {
                continue;
            };
            slot.until = Some(now + WINDOW);
            // The one being sent was not left out.
            out.push(note(
                message,
                std::mem::take(&mut slot.repeats).saturating_sub(1),
            ));
        }
        self.slots
            .retain(|_, s| s.held.is_some() || s.until.is_some_and(|until| now < until));
        out.into_iter().filter_map(|m| self.burst(m, now)).collect()
    }

    /// How many are still untold.
    pub(crate) fn left_out(&self) -> usize {
        self.over
    }
}

/// Puts messages into the queue of a [`Notifier`] without ever waiting.
#[derive(Clone)]
pub(crate) struct Sender {
    queue: mpsc::Sender<Message>,
    full: Arc<AtomicUsize>,
}

impl Sender {
    pub(crate) fn send(&self, notice: Notice, targets: Vec<Target>) {
        if self.queue.try_send((notice, targets)).is_err() {
            self.full.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Delivers on its own thread, so that no target delays the caller. Dropping it waits a few
/// seconds for what was already sent.
pub(crate) struct Notifier {
    sender: Sender,
    close: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Notifier {
    pub(crate) fn start(resolve: Resolve) -> Self {
        let (queue, incoming) = mpsc::channel(256);
        let (close, closed) = oneshot::channel();
        let full = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::clone(&full);
        let thread = std::thread::Builder::new()
            .name("alerts".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => runtime.block_on(dispatch(incoming, closed, resolve, &dropped)),
                    Err(e) => notice::warn(format!("warning: alerts cannot be delivered: {e}")),
                }
            });
        let thread = thread
            .map_err(|e| notice::warn(format!("warning: alerts cannot be delivered: {e}")))
            .ok();
        Self {
            sender: Sender { queue, full },
            close: Some(close),
            thread,
        }
    }

    pub(crate) fn sender(&self) -> Sender {
        self.sender.clone()
    }
}

impl Drop for Notifier {
    fn drop(&mut self) {
        if let Some(close) = self.close.take() {
            let _ = close.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// One queue per target, so messages to it keep their order and a slow one delays only itself.
#[derive(Default)]
struct Targets {
    queues: HashMap<Target, Option<mpsc::Sender<(Notice, String)>>>,
    workers: JoinSet<()>,
    sent: u64,
}

impl Targets {
    fn route(&mut self, (message, targets): Message, resolve: &mut Resolve, full: &AtomicUsize) {
        self.sent += 1;
        let id = format!("{}-{}", std::process::id(), self.sent);
        let mut seen = HashSet::new();
        for target in targets {
            if !seen.insert(target) || !target.wants(message.kind) {
                continue;
            }
            let workers = &mut self.workers;
            let queue = self.queues.entry(target).or_insert_with(|| {
                let address = resolve(target)
                    .map_err(|why| notice::warn(format!("warning: {why}")))
                    .ok()?;
                let (queue, incoming) = mpsc::channel(64);
                workers.spawn(worker(target, address, incoming));
                Some(queue)
            });
            if let Some(queue) = queue
                && queue.try_send((message.clone(), id.clone())).is_err()
            {
                full.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

async fn worker(target: Target, address: Address, mut incoming: mpsc::Receiver<(Notice, String)>) {
    let mut warned = false;
    while let Some((message, id)) = incoming.recv().await {
        if let Err(why) = deliver::deliver(&address, &message, &id).await
            && !std::mem::replace(&mut warned, true)
        {
            notice::warn(format!(
                "warning: alert {} delivery failed: {why} (said once)",
                target.name()
            ));
        }
    }
}

async fn dispatch(
    mut incoming: mpsc::Receiver<Message>,
    mut closed: oneshot::Receiver<()>,
    mut resolve: Resolve,
    full: &AtomicUsize,
) {
    let mut limiter = Limiter::default();
    let mut targets = Targets::default();
    loop {
        let due = limiter.next_due();
        let wait = async {
            match due {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            Some(message) = incoming.recv() => {
                if let Some(message) = limiter.admit(message, Instant::now()) {
                    targets.route(message, &mut resolve, full);
                }
            }
            () = wait => {
                for message in limiter.due(Instant::now(), false) {
                    targets.route(message, &mut resolve, full);
                }
            }
            _ = &mut closed => break,
        }
    }
    while let Ok(message) = incoming.try_recv() {
        if let Some(message) = limiter.admit(message, Instant::now()) {
            targets.route(message, &mut resolve, full);
        }
    }
    for message in limiter.due(Instant::now(), true) {
        targets.route(message, &mut resolve, full);
    }
    let untold = limiter.left_out() + full.load(Ordering::Relaxed);
    if untold > 0 {
        notice::warn(format!(
            "warning: {untold} alerts were left out: too many at once"
        ));
    }
    let Targets {
        queues,
        mut workers,
        ..
    } = targets;
    drop(queues);
    let all = async { while workers.join_next().await.is_some() {} };
    if tokio::time::timeout(FINISH, all).await.is_err() {
        notice::warn("warning: some alerts were not delivered before the program ended".into());
    }
}

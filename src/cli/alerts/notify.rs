//! The queue between what happened and the targets. Sending never blocks, repeats are limited
//! and counted, and a failing target is reported once.

use super::deliver::{self, Address, Target};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use stockwise_bus::{Kind, Notice, notice};
use stockwise_venues::{SecretBackend, is_real};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinSet;

/// Something that repeats is told at most this often.
const WINDOW: Duration = Duration::from_secs(60);
/// Once a day is enough to hear that the day's loss limit is reached.
const DAY: Duration = Duration::from_secs(86_400);
/// No more than this many messages in a [`WINDOW`]; the [`urgent`] ones do not count.
const BURST: usize = 30;
/// How long a command that ends waits for deliveries already started.
const FINISH: Duration = Duration::from_secs(6);
/// The first wait before an [`urgent`] message is tried again; each further one is twice as long.
const RETRY: Duration = Duration::from_secs(2);
/// The longest such wait.
const LONGEST_RETRY: Duration = Duration::from_secs(60);

/// A message and where it goes.
type Message = (Notice, Vec<Target>);

/// Where the saved address of a target is looked up. Runs off the trading path: a keychain may
/// ask the user first.
pub(crate) type Resolve = Arc<dyn Fn(Target) -> Result<Address, String> + Send + Sync>;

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
        let local = if target == Target::Webhook {
            "; `alert_webhook` in ./stockwise.toml is used for `--alert` only"
        } else {
            ""
        };
        return Err(format!(
            "no {name} address is saved; run `stockwise alert set {name}` or set {}{local}",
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
        Kind::ConnectionLost | Kind::ConnectionBack | Kind::SymbolLost | Kind::SymbolBack => {
            format!("connection:{subject}")
        }
        Kind::OrderBlocked => deliver::blocked(notice),
        Kind::DailyLoss => format!("daily:{subject}:{}", field("day")),
        Kind::KillSwitch => "kill".into(),
        Kind::Alert => format!("alert:{subject}:{}", field("condition")),
        Kind::OrderFilled
        | Kind::OrderPartlyFilled
        | Kind::OrderRefused
        | Kind::OrderCancelled
        | Kind::RunFailed
        | Kind::RunMissed
        | Kind::StrategyStopped
        | Kind::SignalsChanged
        | Kind::Test => format!(
            "{}:{subject}:{}:{}",
            notice.kind.name(),
            field("order_id"),
            notice.message
        ),
    }
}

/// What must not be lost in a busy minute: risk limits, a price feed lost or back, and trouble of a
/// strategy that nobody watches.
fn urgent(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::DailyLoss
            | Kind::KillSwitch
            | Kind::OrderBlocked
            | Kind::ConnectionLost
            | Kind::ConnectionBack
            | Kind::RunFailed
            | Kind::RunMissed
            | Kind::StrategyStopped
    )
}

#[derive(Default)]
struct Slot {
    until: Option<Instant>,
    held: Option<Message>,
    repeats: usize,
}

/// Which messages go out now. A repeat within its window waits for the end of it, so the last
/// word is always the current one. A message counts as told only when it is handed out here.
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
    /// Whether a message of `kind` may go out now; if so it counts from here.
    fn room(&mut self, kind: Kind, now: Instant) -> bool {
        while self.sent.front().is_some_and(|at| now - *at >= WINDOW) {
            self.sent.pop_front();
        }
        if urgent(kind) {
            return true;
        }
        let room = self.sent.len() < BURST;
        if room {
            self.sent.push_back(now);
        }
        room
    }

    /// `message`, saying how many others there was no room for.
    fn stamp(&mut self, mut message: Message) -> Message {
        let over = std::mem::take(&mut self.over);
        if over > 0 {
            message.0.message.push_str(&format!(
                " ({over} other alerts left out: too many at once)"
            ));
        }
        message
    }

    pub(crate) fn admit(&mut self, message: Message, now: Instant) -> Option<Message> {
        let kind = message.0.kind;
        let key = key(&message.0);
        if let Some(slot) = self.slots.get_mut(&key)
            && slot.until.is_some_and(|until| now < until)
        {
            // The same day's loss again says nothing new.
            if kind != Kind::DailyLoss {
                slot.repeats += 1;
                slot.held = Some(message);
            }
            return None;
        }
        if !self.room(kind, now) {
            self.over += 1;
            return None;
        }
        let window = if kind == Kind::DailyLoss { DAY } else { WINDOW };
        let slot = self.slots.entry(key).or_default();
        slot.until = Some(now + window);
        // This one is newer than any still held.
        slot.held = None;
        let message = note(message, std::mem::take(&mut slot.repeats));
        Some(self.stamp(message))
    }

    /// When a held message is next due.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        let held = self.slots.values().filter(|s| s.held.is_some());
        held.filter_map(|s| s.until).min()
    }

    /// The held messages whose window is over, or all of them when the program ends.
    pub(crate) fn due(&mut self, now: Instant, ending: bool) -> Vec<Message> {
        let mut out = Vec::new();
        let mut slots = std::mem::take(&mut self.slots);
        for slot in slots.values_mut() {
            if !ending && slot.until.is_some_and(|until| now < until) {
                continue;
            }
            let Some(kind) = slot.held.as_ref().map(|m| m.0.kind) else {
                continue;
            };
            if !self.room(kind, now) {
                if ending {
                    self.over += slot.repeats;
                    slot.held = None;
                } else {
                    // It stays held until the oldest message of the minute has aged out.
                    slot.until = self.sent.front().map(|at| *at + WINDOW);
                }
                continue;
            }
            let Some(message) = slot.held.take() else {
                continue;
            };
            slot.until = Some(now + WINDOW);
            // The one being sent was not left out.
            let message = note(message, std::mem::take(&mut slot.repeats).saturating_sub(1));
            out.push(self.stamp(message));
        }
        slots.retain(|_, s| s.held.is_some() || s.until.is_some_and(|until| now < until));
        self.slots = slots;
        out
    }

    /// How many are still untold.
    pub(crate) fn left_out(&self) -> usize {
        self.over
    }
}

/// Puts messages into the queue of a [`Notifier`] without ever waiting.
#[derive(Clone)]
pub(crate) struct Sender {
    queue: mpsc::UnboundedSender<Message>,
}

impl Sender {
    pub(crate) fn send(&self, notice: Notice, targets: Vec<Target>) {
        // Fails only when the alerts thread could not start, which was said then.
        let _ = self.queue.send((notice, targets));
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
        let (queue, incoming) = mpsc::unbounded_channel();
        let (close, closed) = oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("alerts".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                match runtime {
                    Ok(runtime) => {
                        runtime.block_on(dispatch(incoming, closed, resolve));
                        // A keyring still asking the user must not hold the command open.
                        runtime.shutdown_background();
                    }
                    Err(e) => notice::warn(format!("warning: alerts cannot be delivered: {e}")),
                }
            });
        let thread = thread
            .map_err(|e| notice::warn(format!("warning: alerts cannot be delivered: {e}")))
            .ok();
        Self {
            sender: Sender { queue },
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

type Delivery = (Notice, String);

/// Routine messages kept for a target that is behind. A power of two, as the channel rounds up.
pub(super) const KEPT: usize = 64;

/// The two queues of one target. The urgent one is emptied first and drops nothing; the routine
/// one keeps the newest [`KEPT`].
struct Lanes {
    urgent: mpsc::UnboundedSender<Delivery>,
    routine: broadcast::Sender<Delivery>,
}

/// One worker per target, so messages to it keep their order and a slow one delays only itself.
struct Targets {
    lanes: HashMap<Target, Lanes>,
    workers: JoinSet<()>,
    /// With the process and a count, tells events apart even when a process id comes round again.
    started: i64,
    sent: u64,
}

impl Targets {
    fn route(&mut self, (message, targets): Message, resolve: &Resolve) {
        self.sent += 1;
        let id = format!("{}-{}-{}", std::process::id(), self.started, self.sent);
        let mut seen = HashSet::new();
        for target in targets {
            if !seen.insert(target) || !target.wants(message.kind) {
                continue;
            }
            let workers = &mut self.workers;
            let lanes = self.lanes.entry(target).or_insert_with(|| {
                let (urgent, first) = mpsc::unbounded_channel();
                let (routine, then) = broadcast::channel(KEPT);
                workers.spawn(worker(target, Arc::clone(resolve), first, then));
                Lanes { urgent, routine }
            });
            let delivery = (message.clone(), id.clone());
            // Fails only for a target without an address, which its worker has said.
            if urgent(message.kind) {
                let _ = lanes.urgent.send(delivery);
            } else {
                let _ = lanes.routine.send(delivery);
            }
        }
    }
}

/// Wait before trying again. Returns early when the command ends, for one last try.
async fn pause(wait: Duration, urgent: &mpsc::UnboundedReceiver<Delivery>) {
    let until = Instant::now() + wait;
    while Instant::now() < until && !urgent.is_closed() {
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

pub(super) async fn worker(
    target: Target,
    resolve: Resolve,
    mut urgent: mpsc::UnboundedReceiver<Delivery>,
    mut routine: broadcast::Receiver<Delivery>,
) {
    // A keyring may block while it asks the user.
    let address = match tokio::task::spawn_blocking(move || resolve(target)).await {
        Ok(Ok(address)) => address,
        Ok(Err(why)) => return notice::warn(format!("warning: {why}")),
        Err(_) => return,
    };
    let mut warned = false;
    // Routine messages left out that no delivered message has told of yet.
    let mut left_out = 0;
    let mut open = true;
    loop {
        let (mut message, id) = tokio::select! {
            biased;
            Some(next) = urgent.recv() => next,
            next = routine.recv(), if open => match next {
                Ok(next) => next,
                Err(broadcast::error::RecvError::Lagged(older)) => {
                    left_out += older;
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    open = false;
                    continue;
                }
            },
            else => break,
        };
        if left_out > 0 {
            message.message.push_str(&format!(
                " ({left_out} older alerts left out: {} was behind)",
                target.name()
            ));
        }
        let must_arrive = self::urgent(message.kind);
        let mut wait = RETRY;
        loop {
            let ending = urgent.is_closed();
            let Err(failure) = deliver::deliver(&address, &message, &id).await else {
                left_out = 0;
                break;
            };
            let why = failure.why;
            let again = must_arrive && failure.passing && !ending;
            if must_arrive && !again {
                notice::warn(format!(
                    "warning: alert not delivered to {}: {why}: {}",
                    target.name(),
                    message.message
                ));
                warned = true;
            } else if !std::mem::replace(&mut warned, true) {
                notice::warn(format!(
                    "warning: alert {} delivery failed: {why} (said once)",
                    target.name()
                ));
            }
            if !again {
                break;
            }
            pause(wait, &urgent).await;
            wait = (wait * 2).min(LONGEST_RETRY);
        }
    }
}

async fn dispatch(
    mut incoming: mpsc::UnboundedReceiver<Message>,
    mut closed: oneshot::Receiver<()>,
    resolve: Resolve,
) {
    let mut limiter = Limiter::default();
    let mut targets = Targets {
        lanes: HashMap::new(),
        workers: JoinSet::new(),
        started: chrono::Utc::now().timestamp(),
        sent: 0,
    };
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
                    targets.route(message, &resolve);
                }
            }
            () = wait => {
                for message in limiter.due(Instant::now(), false) {
                    targets.route(message, &resolve);
                }
            }
            _ = &mut closed => break,
        }
    }
    while let Ok(message) = incoming.try_recv() {
        if let Some(message) = limiter.admit(message, Instant::now()) {
            targets.route(message, &resolve);
        }
    }
    for message in limiter.due(Instant::now(), true) {
        targets.route(message, &resolve);
    }
    let untold = limiter.left_out();
    if untold > 0 {
        notice::warn(format!(
            "warning: {untold} alerts were left out: too many at once"
        ));
    }
    let Targets {
        lanes, mut workers, ..
    } = targets;
    drop(lanes);
    let all = async { while workers.join_next().await.is_some() {} };
    if tokio::time::timeout(FINISH, all).await.is_err() {
        notice::warn("warning: some alerts were not delivered before the program ended".into());
    }
}

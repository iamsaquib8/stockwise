//! Background market data for the desk: live quotes, closing prices and exchange rates.

use crate::app::DeskState;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use stockwise_types::{InstrumentId, MarketEvent, Price, Tick};
use stockwise_venues::{LiveConfig, LiveFeed, MarketFeed};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

/// How often exchange rates and previous closes are read again.
const SLOW_POLL: Duration = Duration::from_secs(60);
const CLOSE_RETRY: Duration = Duration::from_secs(5);

/// The feeds of the active group. Replacing or dropping it ends every task and socket.
struct Running {
    symbols: BTreeSet<InstrumentId>,
    live: LiveFeed,
    events: mpsc::Receiver<MarketEvent>,
    closes: mpsc::UnboundedReceiver<(Tick, Option<Price>)>,
    _close_tasks: JoinSet<()>,
}

/// Feeds whatever the desk shows, following the active group.
pub(crate) struct DeskFeeds {
    market: Arc<dyn MarketFeed>,
    config: LiveConfig,
    running: Option<Running>,
    /// Quotes the waiting orders have not been shown yet.
    ticks: Vec<Tick>,
}

impl DeskFeeds {
    pub(crate) fn new(market: Arc<dyn MarketFeed>, config: LiveConfig) -> Self {
        Self {
            market,
            config,
            running: None,
            ticks: Vec::new(),
        }
    }

    /// Forget the current feeds, so that the next [`Self::pump`] asks for everything again.
    pub(crate) fn restart(&mut self) {
        self.running = None;
    }

    /// The quotes since the last call for instruments with a waiting order.
    pub(crate) fn take_ticks(&mut self) -> Vec<Tick> {
        std::mem::take(&mut self.ticks)
    }

    /// Bring `state` up to date without waiting. Returns whether a price arrived.
    pub(crate) fn pump(&mut self, state: &mut DeskState) -> bool {
        let quoted: BTreeSet<InstrumentId> = state.quoted_instruments().into_iter().collect();
        let mut symbols = quoted.clone();
        symbols.extend(state.needed_rates());
        let running = match &mut self.running {
            Some(running) if running.symbols == symbols => running,
            slot => {
                // The old sockets close before the new ones open.
                *slot = None;
                slot.insert(start(&self.market, &self.config, &quoted, symbols))
            }
        };

        let selected = state.selected_instrument();
        let mut changed = false;
        while let Ok(event) = running.events.try_recv() {
            if let MarketEvent::Tick(tick) = event {
                on_tick(state, &mut self.ticks, tick);
                changed = true;
            }
        }
        while let Ok((tick, close)) = running.closes.try_recv() {
            state.apply_prev_close(&tick, close, crate::runner::now_ns());
            changed = true;
        }
        // Rates that did not move are not repeated on the channel, but still count as current.
        for id in running.symbols.difference(&quoted) {
            if let Some(feed) = running.live.state(id).filter(|s| !s.stale)
                && feed.error.is_none()
                && let Some(tick) = &feed.latest
            {
                state.fx.record(tick, state.now_ns);
            }
        }
        if changed {
            state.select(selected.as_ref());
        }
        state.sync_feed(|id| running.live.state(id));
        changed
    }
}

/// Every quote the desk receives comes through here, once and in order.
fn on_tick(state: &mut DeskState, ticks: &mut Vec<Tick>, tick: Tick) {
    state.apply_quote(&tick);
    if state.is_waiting(&tick.instrument) {
        ticks.push(tick);
    }
}

fn start(
    market: &Arc<dyn MarketFeed>,
    config: &LiveConfig,
    quoted: &BTreeSet<InstrumentId>,
    symbols: BTreeSet<InstrumentId>,
) -> Running {
    let mut config = config.clone();
    for rate in symbols.difference(quoted) {
        config.poll_overrides.insert(rate.clone(), SLOW_POLL);
    }
    let ids: Vec<InstrumentId> = symbols.iter().cloned().collect();
    let (live, events) = LiveFeed::start(&ids, Arc::clone(market), config);

    let (tx, closes) = mpsc::unbounded_channel();
    let mut close_tasks = JoinSet::new();
    for id in quoted {
        close_tasks.spawn(watch_close(Arc::clone(market), id.clone(), tx.clone()));
    }
    Running {
        symbols,
        live,
        events,
        closes,
        _close_tasks: close_tasks,
    }
}

/// Live quotes do not say what a change is measured from, so read that on its own.
async fn watch_close(
    market: Arc<dyn MarketFeed>,
    instrument: InstrumentId,
    closes: mpsc::UnboundedSender<(Tick, Option<Price>)>,
) {
    loop {
        let wait = match market.fetch_quote_with_prev_close(&instrument).await {
            Ok(quote) => {
                let _ = closes.send(quote);
                SLOW_POLL
            }
            Err(_) => CLOSE_RETRY,
        };
        tokio::time::sleep(wait).await;
    }
}

/// Settings whose sockets all go to this computer, where nobody listens.
#[cfg(test)]
pub(crate) fn no_sockets() -> LiveConfig {
    let nobody = || "ws://127.0.0.1:1".to_string();
    LiveConfig {
        yahoo_url: nobody(),
        binance_url: nobody(),
        coinbase_url: nobody(),
        ..LiveConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{WatchGroupState, render_text};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use stockwise_types::Currency;
    use stockwise_venues::{BinanceFeed, CoinbaseFeed, KeylessRouter, YahooFeed};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// Counts requests by ticker.
    type Calls = Arc<Mutex<BTreeMap<String, u32>>>;

    /// A local Yahoo that closed at 100 and now says 110 for everything.
    async fn yahoo() -> (String, Calls) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Calls::default();
        let seen = Arc::clone(&calls);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                tokio::spawn(async move {
                    let mut buf = [0_u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = request.split(['?', ' ']).nth(1).unwrap_or_default();
                    let ticker = path.rsplit('/').next().unwrap_or_default().to_string();
                    *seen.lock().unwrap().entry(ticker).or_default() += 1;
                    let body = r#"{"price":"110","bid":"109","ask":"111","size":"1","volume":"1","time":"2026-12-22T12:00:00Z","open":"100","last":"110","chart":{"error":null,"result":[{"meta":{"regularMarketPrice":110,"chartPreviousClose":100}}]}}"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });
        (url, calls)
    }

    /// A socket that opens and never says a word, so the quotes are polled and no stream is down.
    async fn quiet_socket() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _open = listener;
            std::future::pending::<()>().await;
        });
        url
    }

    async fn desk(groups: &[&[&str]]) -> (DeskState, DeskFeeds, Calls) {
        let (url, calls) = yahoo().await;
        let router = KeylessRouter::from_feeds(
            BinanceFeed::with_base_url("http://127.0.0.1:1").unwrap(),
            CoinbaseFeed::with_base_url(url.clone()).unwrap(),
            YahooFeed::with_base_url(url).unwrap(),
        );
        let config = LiveConfig {
            poll_interval: Duration::ZERO,
            yahoo_url: quiet_socket().await,
            ..no_sockets()
        };
        let groups = groups.iter().map(|symbols| {
            let ids = symbols.iter().map(|s| s.parse().unwrap()).collect();
            WatchGroupState::new("group", ids)
        });
        let mut state = DeskState::new(groups.collect(), Currency::USD, 1_000);
        state.now_ns = crate::runner::now_ns();
        (state, DeskFeeds::new(Arc::new(router), config), calls)
    }

    async fn pump_until(
        state: &mut DeskState,
        feeds: &mut DeskFeeds,
        done: impl Fn(&DeskState) -> bool,
    ) {
        for _ in 0..500 {
            state.now_ns = crate::runner::now_ns();
            feeds.pump(state);
            if done(state) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("not in time:\n{}", render_text(state, 120, 24));
    }

    #[tokio::test]
    async fn quotes_changes_and_rates_reach_the_screen() {
        let (mut state, mut feeds, _) = desk(&[&["AAPL", "TCS.NS"]]).await;
        assert!(!feeds.pump(&mut state), "the first call must not wait");
        assert!(render_text(&state, 80, 24).contains("loading"));
        pump_until(&mut state, &mut feeds, |s| {
            render_text(s, 80, 24).matches("+10.00%").count() == 2
        })
        .await;
        let screen = render_text(&state, 80, 24);
        assert!(screen.contains("○ polled"), "{screen}");
        assert!(!screen.contains("USDINR"), "a rate is not a row: {screen}");
    }

    #[tokio::test]
    async fn changing_the_group_stops_the_old_requests() {
        let (mut state, mut feeds, calls) = desk(&[&["AAPL"], &["MSFT"]]).await;
        let priced = |s: &DeskState| s.sorted_rows()[0].last.is_some();
        pump_until(&mut state, &mut feeds, priced).await;
        assert!(state.order_quote(&"AAPL".parse().unwrap()).is_ok());

        state.next_group();
        pump_until(&mut state, &mut feeds, priced).await;
        // Let a request that had already left arrive before counting.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let count = |ticker: &str| calls.lock().unwrap()[ticker];
        let (old, new) = (count("AAPL"), count("MSFT"));
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(count("AAPL"), old, "the old group is still polled");
        assert!(count("MSFT") > new);
        assert!(
            state.order_quote(&"AAPL".parse().unwrap()).is_err(),
            "a price nobody updates is no quote"
        );
    }

    #[tokio::test]
    async fn a_dead_socket_and_a_failing_symbol_are_visible() {
        // Only the socket of Yahoo can be opened here. Coinbase still answers polls, Binance nothing.
        let (mut state, mut feeds, _) =
            desk(&[&["BINANCE:BTCUSDT", "COINBASE:BTC-USD", "AAPL"]]).await;
        pump_until(&mut state, &mut feeds, |s| {
            let screen = render_text(s, 80, 24);
            ["✕ failing", "↯ dropped", "○ polled"]
                .iter()
                .all(|word| screen.contains(word))
        })
        .await;
        assert!(
            state
                .order_quote(&"BINANCE:BTCUSDT".parse().unwrap())
                .is_err()
        );
    }
}

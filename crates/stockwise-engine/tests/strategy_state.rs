//! A strategy that is built anew for each day and given what the one before it saved trades like one
//! that was never stopped. `run --once` depends on it.

use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use std::collections::BTreeMap;
use stockwise_bus::{EventEnvelope, SimulatedClock};
use stockwise_engine::{
    CostModel, FillModel, FillTiming, MissedRebalance, PortfolioLedger, ReplayConfig, Strategy,
    StrategyContext, TomlStrategySpec, run_replay,
};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, Fill, MarketEvent, Money, OrderIntent, Price, RiskLimits,
};

const DAY: i64 = 86_400 * 1_000_000_000;

fn spec(body: &str) -> TomlStrategySpec {
    let symbols = ["AAA", "BBB", "CCC"].map(|s| s.parse().unwrap());
    toml::from_str::<TomlStrategySpec>(body)
        .unwrap()
        .with_symbols(&symbols)
}

/// Stops after every event. The next strategy sees the past bars without an account and then gets
/// only what the last one saved.
struct Restarted {
    spec: TomlStrategySpec,
    now: Box<dyn Strategy>,
    past: Vec<EventEnvelope<MarketEvent>>,
    /// The account's id of each order. Each start puts a text of its own before those of the strategy,
    /// as `run` does.
    stored: BTreeMap<String, String>,
    /// What is saved is thrown away.
    forgetful: bool,
}

impl Restarted {
    fn new(spec: &TomlStrategySpec, forgetful: bool) -> Self {
        Self {
            now: spec.clone().build().unwrap(),
            spec: spec.clone(),
            past: Vec::new(),
            stored: BTreeMap::new(),
            forgetful,
        }
    }
}

impl Strategy for Restarted {
    fn name(&self) -> &str {
        "restarted"
    }

    fn on_event(
        &mut self,
        env: &EventEnvelope<MarketEvent>,
        ctx: &StrategyContext<'_>,
    ) -> Vec<OrderIntent> {
        let saved = self.now.save();
        self.now = self.spec.clone().build().unwrap();
        let prefix = format!("start{}", self.past.len());
        self.now.set_order_prefix(&prefix);
        let (ledger, mut prices) = (PortfolioLedger::new(), BTreeMap::new());
        for past in &self.past {
            if let MarketEvent::Bar(bar) = &past.payload {
                prices.insert(bar.instrument.clone(), bar.close);
            }
            let clock = SimulatedClock::new(past.payload.ts_ns());
            let nothing = StrategyContext::new(&clock, &ledger, &prices);
            self.now.on_event(past, &nothing);
        }
        if let Some(saved) = saved.filter(|_| !self.forgetful) {
            // It has to survive a file.
            let text = saved.to_string();
            self.now
                .restore(&serde_json::from_str(&text).unwrap())
                .unwrap();
        }
        self.past.push(env.clone());
        let mut intents = self.now.on_event(env, ctx);
        for intent in &mut intents {
            match intent {
                OrderIntent::Submit {
                    client_order_id, ..
                } => {
                    let stored = format!("{prefix}-{client_order_id}");
                    self.stored.insert(client_order_id.clone(), stored.clone());
                    *client_order_id = stored;
                }
                OrderIntent::Cancel {
                    client_order_id, ..
                }
                | OrderIntent::Amend {
                    client_order_id, ..
                } => client_order_id.clone_from(&self.stored[client_order_id]),
            }
        }
        intents
    }

    fn on_execution(&mut self, env: &EventEnvelope<ExecutionEvent>, ctx: &StrategyContext<'_>) {
        let mut env = env.clone();
        match &mut env.payload {
            ExecutionEvent::Filled(Fill {
                client_order_id, ..
            })
            | ExecutionEvent::Accepted {
                client_order_id, ..
            }
            | ExecutionEvent::Cancelled { client_order_id }
            | ExecutionEvent::Rejected {
                client_order_id, ..
            } => {
                let own = client_order_id.split_once('-').unwrap().1;
                *client_order_id = own.to_string();
            }
        }
        self.now.on_execution(&env, ctx);
    }
}

/// 150 days of three shares, some of them without a trade.
fn days() -> Vec<MarketEvent> {
    let mut seed = 5_u64;
    let mut next = |span: i64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (seed >> 33) as i64 % (2 * span + 1) - span
    };
    let mut last = [1000_i64; 3];
    let mut out = Vec::new();
    for day in 0..150 {
        for (symbol, last) in ["AAA", "BBB", "CCC"].iter().zip(&mut last) {
            let quiet = next(10) > 6;
            let open = if quiet { *last } else { *last + next(20) };
            let close = if quiet { open } else { open + next(40) };
            *last = close.max(200);
            let px = |v: i64| Price::try_new(v.into()).unwrap();
            let open_ts_ns = (20_100 + day) * DAY + DAY * 29 / 48;
            out.push(MarketEvent::Bar(Bar {
                instrument: symbol.parse().unwrap(),
                open_ts_ns,
                close_ts_ns: open_ts_ns + DAY - 1,
                open: px(open),
                high: px(open.max(*last)),
                low: px(open.min(*last)),
                close: px(*last),
                volume: if quiet { dec!(0) } else { dec!(300) },
            }));
        }
    }
    out
}

/// Day, share, side, quantity and price of each fill.
fn trades(strategy: &mut dyn Strategy, fill_model: FillModel) -> Vec<String> {
    let cfg = ReplayConfig {
        initial_cash: Money::new(dec!(100_000), Currency::USD),
        cost_model: CostModel::us_zero(),
        risk_limits: RiskLimits {
            max_order_notional: dec!(10_000_000),
            max_position_weight_pct: dec!(100),
            max_daily_loss: dec!(10_000_000),
            kill_switch_armed: false,
        },
        allow_short: false,
        fill_timing: FillTiming::NextOpen,
        fill_model,
        dividends: Default::default(),
    };
    let result = run_replay(strategy, &days(), &cfg).unwrap();
    let fills = result.fills.iter();
    fills
        .map(|f| {
            let (day, id) = (f.ts_ns / DAY, &f.instrument);
            format!("{day} {id} {:?} {} {}", f.side, f.fill_qty, f.fill_price)
        })
        .collect()
}

fn check(body: &str, fill_model: FillModel) {
    let spec = spec(body);
    let want = trades(spec.clone().build().unwrap().as_mut(), fill_model);
    assert!(want.len() > 10, "{want:?}");
    let got = trades(&mut Restarted::new(&spec, false), fill_model);
    assert_eq!(got, want);
    // The test would notice a strategy that saves nothing.
    let lost = trades(&mut Restarted::new(&spec, true), fill_model);
    assert_ne!(lost, want);
}

const BASKET: &str = "name='b'\nkind='rebalance'\nevery='month'\ndrift='4%'\nmin_trade='0.1%'\n";

#[test]
fn a_basket_keeps_its_rebalance_dates_and_targets_over_a_restart() {
    check(BASKET, FillModel::Fixed);
}

#[test]
fn a_basket_keeps_its_unfinished_orders_over_a_restart() {
    // So little volume that orders go on for days, and buys wait for the cash of sells.
    let max_volume_pct: Decimal = dec!(5);
    check(
        BASKET,
        FillModel::SquareRoot {
            max_volume_pct,
            price_limits: true,
        },
    );
}

#[test]
fn a_sized_buy_that_waits_keeps_its_cash_over_a_restart() {
    check(
        "name='r'\nkind='rules'\nsize='60%'\nentry=['close > open']\nexit=['close < open']",
        FillModel::Fixed,
    );
}

#[test]
fn a_basket_names_a_rebalance_that_it_could_not_make() {
    let mut strategy = spec(BASKET).build().unwrap();
    let mut prices = BTreeMap::new();
    let mut rich = PortfolioLedger::new();
    rich.set_cash(Money::new(dec!(100_000), Currency::USD));
    let poor = PortfolioLedger::new();
    // 20100 is 12 January 2025. The account is not there from the 31st to 2 February.
    let mut seen = Vec::new();
    for event in days() {
        let MarketEvent::Bar(bar) = &event else {
            unreachable!()
        };
        prices.insert(bar.instrument.clone(), bar.close);
        let day = bar.open_ts_ns / DAY;
        let ledger = if (20_119..20_122).contains(&day) {
            &poor
        } else {
            &rich
        };
        let clock = SimulatedClock::new(bar.close_ts_ns);
        let ctx = StrategyContext::new(&clock, ledger, &prices);
        let env = EventEnvelope::new(
            stockwise_bus::MonotonicSeq(1),
            1,
            stockwise_bus::EventPriority::Market,
            event.clone(),
        );
        strategy.on_event(&env, &ctx);
        if seen.last() != Some(&strategy.missed_rebalance()) {
            seen.push(strategy.missed_rebalance());
        }
        if day == 20_123 {
            break;
        }
    }
    let due = |made_up| {
        Some(MissedRebalance {
            // 1 February.
            day: 20_120,
            made_up,
        })
    };
    assert_eq!(seen, [None, due(false), due(true)]);
}

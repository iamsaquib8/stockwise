//! Strategies that trade made-up prices on paper, day by day, and leave behind what `run` leaves. For tests only.

use crate::cli::run_log::{self, Asked, Line, Seen, Settings};
use rust_decimal_macros::dec;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use stockwise_bus::{EventEnvelope, EventPriority, MonotonicSeq, SimulatedClock};
use stockwise_engine::{PaperBackplane, PriceList, Strategy, StrategyContext, TomlStrategySpec};
use stockwise_types::{
    Bar, Currency, ExecutionEvent, InstrumentId, MarketEvent, Money, OrderIntent, Price, RiskLimits,
};

const DAY_NS: i64 = 86_400 * 1_000_000_000;

pub(crate) const LIMITS: RiskLimits = RiskLimits {
    max_order_notional: dec!(1000000),
    max_position_weight_pct: dec!(100),
    max_daily_loss: dec!(1000000),
    kill_switch_armed: false,
};

/// One strategy file, and when it was on.
pub(crate) struct Practice<'a> {
    pub text: &'a str,
    pub symbols: &'a [&'a str],
    pub from_ns: i64,
    /// Days since 1970 on which the computer was off.
    pub off: &'a [i64],
}

struct Trader {
    spec: TomlStrategySpec,
    strategy: Box<dyn Strategy>,
    prefix: String,
    lines: Vec<Line>,
}

fn envelope<T>(ts_ns: i64, priority: EventPriority, payload: T) -> EventEnvelope<T> {
    EventEnvelope::new(MonotonicSeq::new(1), ts_ns, priority, payload)
}

fn events(bars: &[Bar]) -> Vec<MarketEvent> {
    bars.iter().cloned().map(MarketEvent::Bar).collect()
}

/// Let `all` trade in the account at `account`, each share with the daily bars in `bars`.
pub(crate) fn practise(account: &Path, all: &[Practice<'_>], bars: &[Bar]) {
    let mut bars = bars.to_vec();
    bars.sort_by_key(|b| b.close_ts_ns);
    let own = |ids: &[InstrumentId], until: i64| -> Vec<Bar> {
        let own = bars
            .iter()
            .filter(|b| ids.contains(&b.instrument) && b.close_ts_ns <= until);
        own.cloned().collect()
    };
    let mut paper = PaperBackplane::open(account).unwrap();
    for bar in &bars {
        let currency = bar.instrument.infer_currency(Currency::USD);
        let cash = Money::new(dec!(500000), currency);
        paper.ensure_currency_cash(cash).unwrap();
    }
    let cash =
        |ids: &[InstrumentId]| Money::new(dec!(500000), ids[0].infer_currency(Currency::USD));
    let mut traders: Vec<Trader> = all
        .iter()
        .map(|one| {
            let ids: Vec<InstrumentId> = one.symbols.iter().map(|s| s.parse().unwrap()).collect();
            let spec = TomlStrategySpec::from_toml(one.text)
                .unwrap()
                .with_symbols(&ids);
            let file = Some(one.text.to_string());
            let settings =
                Settings::of(one.from_ns, "./mine.toml", file, None, &spec, "1d", LIMITS);
            let prefix = format!("run-{}", one.from_ns);
            let mut strategy = spec
                .build_warm(&events(&own(&ids, one.from_ns)), cash(&ids))
                .unwrap();
            strategy.set_order_prefix(&prefix);
            Trader {
                spec,
                strategy,
                prefix,
                lines: vec![Line::Start(Box::new(settings))],
            }
        })
        .collect();

    let first = all.iter().map(|one| one.from_ns).min().unwrap();
    let days: BTreeSet<i64> = bars
        .iter()
        .filter(|b| b.close_ts_ns > first)
        .map(|b| b.open_ts_ns.div_euclid(DAY_NS))
        .collect();
    let mut marks: BTreeMap<InstrumentId, Price> = BTreeMap::new();
    for bar in bars.iter().filter(|b| b.close_ts_ns <= first) {
        marks.insert(bar.instrument.clone(), bar.close);
    }
    for day in days {
        let today: Vec<Bar> = bars
            .iter()
            .filter(|b| b.open_ts_ns.div_euclid(DAY_NS) == day)
            .cloned()
            .collect();
        let clock = SimulatedClock::new(today[0].open_ts_ns);
        for bar in &today {
            let event = MarketEvent::Bar(bar.clone());
            let told = paper
                .on_market(&event, &LIMITS, &marks, bar.close_ts_ns)
                .unwrap();
            for mut told in told {
                let id = match &mut told {
                    ExecutionEvent::Filled(fill) => &mut fill.client_order_id,
                    ExecutionEvent::Cancelled { client_order_id }
                    | ExecutionEvent::Rejected {
                        client_order_id, ..
                    } => client_order_id,
                    _ => continue,
                };
                let whose =
                    |t: &&mut Trader| id.starts_with(&format!("{}-{}-", t.prefix, t.spec.name));
                let trader = traders.iter_mut().find(whose).unwrap();
                let stored = id.clone();
                *id = stored[trader.prefix.len() + 1..].to_string();
                trader.lines.push(match &told {
                    ExecutionEvent::Filled(_) => Line::Filled { id: stored },
                    _ => Line::Ended {
                        id: stored,
                        reason: None,
                    },
                });
                let ctx = StrategyContext::new(&clock, paper.ledger(), &marks);
                let told = envelope(bar.open_ts_ns, EventPriority::Execution, told);
                trader.strategy.on_execution(&told, &ctx);
            }
            marks.insert(bar.instrument.clone(), bar.close);
        }
        for (one, trader) in all.iter().zip(&mut traders) {
            let ids = &trader.spec.symbols;
            let mine = |b: &&Bar| ids.contains(&b.instrument) && b.close_ts_ns > one.from_ns;
            let mine: Vec<Bar> = today.iter().filter(mine).cloned().collect();
            let Some(close_ns) = mine.iter().map(|b| b.close_ts_ns).max() else {
                continue;
            };
            if one.off.contains(&day) {
                let earlier = events(&own(ids, close_ns));
                trader.strategy = trader.spec.build_warm(&earlier, cash(ids)).unwrap();
                trader.strategy.set_order_prefix(&trader.prefix);
                continue;
            }
            let mut asked = Vec::new();
            let mut reasons: BTreeMap<String, _> = BTreeMap::new();
            for bar in &mine {
                let ctx = StrategyContext::new(&clock, paper.ledger(), &marks);
                let event = MarketEvent::Bar(bar.clone());
                let event = envelope(bar.close_ts_ns, EventPriority::Market, event);
                asked.extend(trader.strategy.on_event(&event, &ctx));
                reasons.extend(trader.strategy.reasons());
            }
            let ctx = StrategyContext::new(&clock, paper.ledger(), &marks);
            asked.extend(trader.strategy.on_bars_end(close_ns, &[], &ctx));
            reasons.extend(trader.strategy.reasons());
            let mut orders: BTreeMap<InstrumentId, Vec<Asked>> = BTreeMap::new();
            for mut intent in asked {
                let OrderIntent::Submit {
                    client_order_id,
                    instrument,
                    side,
                    ..
                } = &mut intent
                else {
                    continue;
                };
                let reason = reasons.get(client_order_id.as_str()).cloned();
                *client_order_id = format!("{}-{client_order_id}", trader.prefix);
                let (id, instrument, side) = (client_order_id.clone(), instrument.clone(), *side);
                let currency = instrument.infer_currency(Currency::USD);
                let costs = PriceList::default().for_instrument(&instrument);
                paper
                    .submit_for_next_price(
                        &intent,
                        marks[&instrument],
                        currency,
                        &costs,
                        &LIMITS,
                        &marks,
                        close_ns,
                    )
                    .unwrap();
                if let Some(reason) = &reason {
                    paper.set_reason(&id, &reason.text).unwrap();
                }
                orders.entry(instrument.clone()).or_default().push(Asked {
                    id,
                    symbol: instrument.to_string(),
                    side,
                    reason,
                });
            }
            for bar in &mine {
                trader.lines.push(Line::Bar(Seen {
                    symbol: bar.instrument.to_string(),
                    open_ns: bar.open_ts_ns,
                    close_ns: bar.close_ts_ns,
                    traded: true,
                    orders: orders.remove(&bar.instrument).unwrap_or_default(),
                }));
            }
        }
    }
    let end = bars.last().unwrap().close_ts_ns + 60 * 1_000_000_000;
    let folder = run_log::dir_beside(account);
    std::fs::create_dir_all(&folder).unwrap();
    for (n, trader) in traders.iter_mut().enumerate() {
        trader.lines.push(Line::Stop { at_ns: end });
        let text: String = (trader.lines.iter())
            .map(|line| serde_json::to_string(line).unwrap() + "\n")
            .collect();
        std::fs::write(folder.join(format!("{}-{n}.jsonl", all[n].from_ns)), text).unwrap();
    }
}

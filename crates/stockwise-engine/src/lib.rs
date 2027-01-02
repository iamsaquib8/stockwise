//! Unified strategy runtime, streaming indicators, `Decimal` cost models,
//! portfolio ledger, pre-trade risk gate, replay/paper/live backplanes, and
//! quantitative validation statistics for StockWise.

pub mod alert_notes;
pub mod benchmark;
pub mod breakdown;
pub mod calendar;
pub mod comparison;
pub mod costs;
pub mod dividends;
pub mod earnings;
pub mod error;
pub mod exits;
mod extension;
pub mod figures;
pub mod file_format;
pub mod fill;
pub mod grid;
pub mod indicators;
pub mod insights;
pub mod ledger;
pub mod live;
pub mod loss_limit;
pub mod money_weighted;
pub mod paper;
mod paper_copy;
pub mod paper_dividends;
mod paper_notes;
mod paper_rename;
mod paper_splits;
pub mod paper_trades;
mod paper_units;
mod periods;
pub mod price_limit;
pub mod proposal_queue;
pub mod reason;
pub mod rebalance;
pub mod replay;
pub mod returns;
pub mod risk_gate;
pub mod risk_radar;
mod room;
pub mod rules;
pub mod screen;
pub mod screen_log;
pub mod screen_score;
pub mod session;
mod short;
pub mod signal;
pub mod signal_log;
pub mod signal_news;
pub mod signal_score;
pub mod sim;
pub mod sizing;
pub mod stats;
pub mod strategies;
pub mod strategy;
pub mod test_curves;
pub mod test_log;
pub mod today;
pub mod toml_strategy;
pub mod validation;
pub mod verdict;
pub mod volume;

pub use alert_notes::{AlertCheck, AlertNotes, AlertState, QueuedAlert};
pub use breakdown::{Breakdown, breakdown};
pub use comparison::{Candidate, Choice, Highest, Together, compare_candidates};
pub use costs::{Brokerage, Charges, CostEstimate, CostModel, Least, PriceList, SmallSale};
pub use dividends::{DividendPayment, DividendSet, DividendSummary, closed_results};
pub use earnings::{
    CACHE_FILE_NAME, CorporateEvent, CorporateEventKind, DEFAULT_BADGE_DAYS, EarningsBlock,
    EarningsCalendar, OVERRIDE_FILE_NAMES, blocked_message, trading_days_between,
};
pub use error::{EngineError, RiskRejectReason};
pub use exits::TrailingStopStrategy;
pub use extension::{EXTENSION_ATR, EXTENSION_AVERAGE, extension, extension_text};
pub use figures::{Figures, Item, Origin, ShareFigures};
pub use file_format::{FormatVersion, SETTINGS_FILE_FORMAT, STRATEGY_FILE_FORMAT, newer_format};
pub use grid::{
    DEFAULT_MAX_GRID_COMBINATIONS, ExpandedGrid, GridConfig, GridEvaluation, GridReport, GridSpec,
    GridTrial, HARD_MAX_GRID_COMBINATIONS, expand_grid, run_grid_search,
};
pub use indicators::{
    AtrState, BollingerBands, BollingerState, EmaState, MacdState, MacdValue, PriorExtremeState,
    RsiState, SmaState, StochasticState, StochasticValue, VwapState,
};
pub use ledger::PortfolioLedger;
pub use live::{LiveBackplane, LiveConfirmation, LiveOrderRouter};
pub use loss_limit::{
    BestDay, LossLimit, LossLimitEffect, StoppedBuying, loss_limit_effect, parse_max_drawdown,
};
pub use paper::{PaperBackplane, PaperBroker, check_order_pricing, opening_buys};
pub use paper_copy::copy_database;
pub use paper_dividends::PaperDividendRecord;
pub use paper_notes::{LONGEST_NOTE, OrderNote, clean_note};
pub use paper_splits::{BookedSplit, SplitCheck, SplitOutcome, price_jumped, split_since};
pub use paper_trades::{RoundTrip, TripState};
pub use proposal_queue::{
    DEFAULT_TTL_NS, NewProposal, ParseProposalStatusError, Proposal, ProposalQueue, ProposalStatus,
    QUEUE_FILE, RiskVerdict, StageOutcome,
};
pub use reason::{Reason, ReasonKind, Reasons};
pub use rebalance::{BasketChoice, Chosen, Every, RebalanceStrategy, Weights};
pub use replay::{ReplayConfig, ReplayResult, run_replay, run_replay_after, run_replay_on};
pub use risk_gate::RiskGate;
pub use rules::{Check, RuleCondition, RulesStrategy, Watched};
pub use screen::{Judged, Status, check_screen, judge};
pub use screen_log::{
    Change, KeptAs, ListKind, SavedFigure, SavedPart, SavedRow, SavedScreen, ScreenLog,
};
pub use session::{Broker, end_bars, ends_of_time, step, warm_up};
pub use short::{Direction, FORCED_ID, ForcedCover, MAINTENANCE_PCT, ShortSummary, ShortTerms};
pub use signal::{Answer, LastDay, MIN_TRADES, ShareSignal, account_for, read_answer, test_share};
pub use signal_log::{LogEntry, Saved, SignalLog};
pub use signal_news::{News, Queued, is_news};
pub use signal_score::{Group, Outcome, Score, ScoredSignal, SharePrices, Turned, Verdict, score};
pub use sim::{ByVolume, FillTiming, NewPrice, OpenOrder, OrderTerms, SimBroker};
pub use sizing::{DEFAULT_ORDER_QTY, SizeRule, SizedStrategy};
pub use stats::{deflated_sharpe, expected_max_sharpe, norm_cdf, norm_ppf, probabilistic_sharpe};
pub use strategies::{BreakoutStrategy, RsiReversionStrategy, SmaCrossStrategy, event_price_f64};
pub use strategy::{HeldOff, MissedRebalance, Strategy, StrategyContext};
pub use test_curves::{TestCurve, TestCurves};
pub use test_log::{
    NOT_TESTED, ONLY_THIS_LOG, SavedIndex, SavedTest, SavedTests, TestCommand, TestEntry, TestLog,
    TestResults, TestedAs, TestedBefore, VsHolding, different, last_test_for,
    last_tests_by_strategy, settings_tried, share, shell_quote, tested_before,
};
pub use today::{QuoteDate, StartPrice};
pub use toml_strategy::{
    Explained, StrategyKind, TomlStrategySpec, load_toml_strategy, parse_toml_strategy,
    resolve_strategy, resolve_strategy_source, resolve_strategy_spec,
};
pub use validation::{
    BestOf, CpcvReport, CpcvTrial, MAX_CPCV_SPLITS, MonteCarloSummary, PboResult, SplitRange,
    WalkForwardChoice, WalkForwardFold, WalkForwardReport, best_of, bootstrap_wins, cold_symbols,
    cpcv_pbo, cpcv_pbo_purged, lead_bars, monte_carlo_bootstrap, period_count, run_cpcv,
    run_cpcv_all, run_walk_forward, split_warmup, walk_forward_choice, walk_forward_splits,
};
pub use volume::{
    CutOrder, DEFAULT_MAX_VOLUME_PCT, FillModel, LimitedBy, LockedOrder, OrderSize, VolumeEffects,
};

/// Crate identifier used during workspace initialization checks.
pub const CRATE_NAME: &str = env!("CARGO_PKG_NAME");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_links_core() {
        assert_eq!(CRATE_NAME, "stockwise-engine");
        assert_eq!(stockwise_types::CRATE_NAME, "stockwise-types");
        assert_eq!(stockwise_bus::CRATE_NAME, "stockwise-bus");
    }
}

/// What the code under test told the alert targets, on this thread.
#[cfg(test)]
pub(crate) mod heard {
    use std::cell::RefCell;
    use stockwise_bus::{Notice, notice};

    thread_local!(static SEEN: RefCell<Vec<Notice>> = const { RefCell::new(Vec::new()) });

    pub(crate) fn start() {
        notice::listen(Box::new(|one| SEEN.with_borrow_mut(|seen| seen.push(one))));
        SEEN.take();
    }

    pub(crate) fn take() -> Vec<Notice> {
        SEEN.take()
    }
}

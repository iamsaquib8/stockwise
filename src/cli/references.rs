//! Prices of the symbols that strategy rules look at without trading them.

use crate::cli::error::bail_invalid;
use crate::cli::{history, symbols};
use anyhow::{Context, Result};
use stockwise_engine::TomlStrategySpec;
use stockwise_types::{Bar, InstrumentId, MarketEvent};
use stockwise_vault::Vault;
use stockwise_venues::references::{Needed, name, no_prices_text};
use stockwise_venues::{Instead, MarketFeed, TimeFrame};

/// A strategy with the prices that its rules look at.
#[derive(Debug)]
pub(super) struct Ready {
    pub(super) spec: TomlStrategySpec,
    /// The last bars that have no official close yet.
    pub(super) unofficial: Vec<Bar>,
    /// What the user should know.
    pub(super) warnings: Vec<String>,
    /// Prices that came from the second source. `warnings` names them too.
    pub(super) instead: Vec<Instead>,
}

impl Ready {
    /// Whether results with these prices may be kept outside the folder of the second source. `traded` are the
    /// prices of the tested symbols that came from it.
    pub(super) fn may_be_saved(&self, traded: &[Instead]) -> bool {
        traded.is_empty() && self.instead.is_empty()
    }
}

/// Load what the rules of `spec` look at for a test over `events`, with enough earlier bars to get
/// their indicators ready. The prices always come from the feed of the symbol, not from exchange files.
pub(super) async fn load(
    spec: TomlStrategySpec,
    feed: &dyn MarketFeed,
    vault: &Vault,
    frame: TimeFrame,
    events: &[MarketEvent],
) -> Result<Ready> {
    let looked_at = spec.reference_symbols()?;
    let mut ready = Ready {
        spec,
        unofficial: Vec::new(),
        warnings: Vec::new(),
        instead: Vec::new(),
    };
    let needed = Needed::new(&ready.spec, frame, events).filter(|_| !looked_at.is_empty());
    let Some(needed) = needed else {
        return Ok(ready);
    };
    let (from, end) = (Some(needed.from), Some(needed.end));
    let mut all = Vec::new();
    for id in &looked_at {
        let lead_ns = needed.lead_ns;
        let loaded = history::load_frame(None, None, feed, vault, id, frame, from, end, lead_ns)
            .await
            .with_context(|| no_prices_text(id));
        let loaded = symbols::suggest(id, loaded).await?;
        ready.warnings.extend(needed.check(id, &loaded.bars)?);
        ready
            .warnings
            .extend(loaded.instead.as_ref().map(Instead::text));
        ready.instead.extend(loaded.instead);
        ready.unofficial.extend(loaded.unofficial);
        all.extend(loaded.bars);
    }
    ready.spec = ready.spec.with_references(all);
    Ok(ready)
}

/// Refuse a symbol whose bars `run` cannot follow.
pub(super) fn ensure_followable(id: &InstrumentId) -> Result<()> {
    if !super::exchange_time::hours_known(id) {
        bail_invalid!(
            "the rules look at {}, and `run` does not know the trading days and hours of its exchange; `backtest` works with it",
            name(id)
        );
    }
    Ok(stockwise_venues::ensure_supported(id)?)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use stockwise_types::{Price, Tick};
    use stockwise_venues::VenueError;

    /// Has no symbol at all.
    pub struct Nothing;

    #[async_trait::async_trait]
    impl MarketFeed for Nothing {
        fn id(&self) -> &str {
            "nothing"
        }

        async fn fetch_quote(&self, _: &InstrumentId) -> Result<Tick, VenueError> {
            Err(VenueError::NotFound("404".into()))
        }

        async fn fetch_bars(
            &self,
            _: &InstrumentId,
            _: &str,
            _: usize,
        ) -> Result<Vec<Bar>, VenueError> {
            Err(VenueError::NotFound("404".into()))
        }

        async fn fetch_bars_between(
            &self,
            _: &InstrumentId,
            _: &str,
            _: i64,
            _: i64,
        ) -> Result<Vec<Bar>, VenueError> {
            Err(VenueError::NotFound("404".into()))
        }
    }

    #[tokio::test]
    async fn an_unknown_symbol_in_the_rules_gets_matches() {
        let dir = std::env::temp_dir().join(format!("stockwise-rules-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let vault = Vault::open(&dir).unwrap();
        // The built-in names know HDFC, so nothing is searched.
        let spec: TomlStrategySpec = toml::from_str(
            "name = 'follow'\nkind = 'rules'\norder_qty = '1'\n\
             entry = ['close of HDFC > 10']\nexit = ['close of HDFC < 5']",
        )
        .unwrap();
        let price = Price::try_new(rust_decimal::Decimal::TEN).unwrap();
        let bar = MarketEvent::Bar(Bar {
            instrument: "INFY.NS".parse().unwrap(),
            open_ts_ns: 19_400 * history::DAY_NS,
            close_ts_ns: 19_401 * history::DAY_NS - 1,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: rust_decimal::Decimal::ONE,
        });
        let err = load(spec, &Nothing, &vault, TimeFrame::D1, &[bar])
            .await
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("(did you mean HDFCBANK.NS, HDFCLIFE.NS, HDFCAMC.NS?)"),
            "{text}"
        );
        assert!(text.contains("which the rules look at"), "{text}");
        drop(vault);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

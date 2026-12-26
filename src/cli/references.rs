//! Prices of the symbols that strategy rules look at without trading them.

use crate::cli::error::bail_invalid;
use crate::cli::{history, symbols};
use anyhow::{Context, Result, bail};
use stockwise_engine::{TomlStrategySpec, lead_bars};
use stockwise_types::{Bar, InstrumentId, MarketEvent};
use stockwise_vault::{SegmentKind, Vault};
use stockwise_venues::MarketFeed;

/// A symbol whose last bar is older than this at the end of a test has stopped or is not up to date.
const OLD_NS: i64 = 10 * history::DAY_NS;

fn name(id: &InstrumentId) -> String {
    id.to_string().trim_start_matches("AUTO:").to_string()
}

/// Load what the rules of `spec` look at for a test over `events`, with enough earlier bars to get
/// their indicators ready. Returns the last bars that have no official close yet, and what the user
/// should know. The prices always come from the feed of the symbol, not from exchange files.
pub(super) async fn load(
    spec: TomlStrategySpec,
    feed: &dyn MarketFeed,
    vault: &Vault,
    kind: SegmentKind,
    events: &[MarketEvent],
) -> Result<(TomlStrategySpec, Vec<Bar>, Vec<String>)> {
    let looked_at = spec.reference_symbols()?;
    let (mut all, mut unofficial, mut warnings) = (Vec::new(), Vec::new(), Vec::new());
    let opens = events.iter().filter_map(|event| match event {
        MarketEvent::Bar(bar) => Some(bar.open_ts_ns),
        _ => None,
    });
    let (Some(from), Some(end)) = (opens.min(), events.iter().map(MarketEvent::ts_ns).max()) else {
        return Ok((spec, unofficial, warnings));
    };
    let warmup = spec.reference_warmup_bars();
    let lead_ns = history::warmup_lead_ns(lead_bars(warmup), kind);
    for id in &looked_at {
        let loaded =
            history::load_from(None, feed, vault, id, kind, Some(from), Some(end), lead_ns)
                .await
                .with_context(|| format!("no prices for {}, which the rules look at", name(id)));
        let (bars, late) = symbols::suggest(id, loaded).await?;
        let Some(last) = bars.last() else {
            bail!("no prices for {}, which the rules look at", name(id));
        };
        let ready = bars.iter().filter(|b| b.close_ts_ns < from).count();
        if ready < warmup {
            warnings.push(format!(
                "the rules need {warmup} bars of {} and it has {ready} from before the test, so \
                 conditions on it are false at first",
                name(id)
            ));
        }
        if end - last.close_ts_ns > OLD_NS {
            warnings.push(format!(
                "the last price of {} is from {}, and the rules use it until the end of the test",
                name(id),
                history::day_of(last.open_ts_ns)
            ));
        }
        unofficial.extend(late);
        all.extend(bars);
    }
    let spec = if looked_at.is_empty() {
        spec
    } else {
        spec.with_references(all)
    };
    Ok((spec, unofficial, warnings))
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
mod tests {
    use super::*;
    use stockwise_types::{Price, Tick};
    use stockwise_venues::VenueError;

    /// Has no symbol at all.
    struct Nothing;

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
        let err = load(spec, &Nothing, &vault, SegmentKind::Bars1d, &[bar])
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

//! What several strategies tested on the same bars come to together. Each number counts all of them,
//! because the best of many looks good by luck.

use crate::validation::{WalkForwardReport, best_of, bootstrap_wins, walk_forward_choice};
use serde::Serialize;

/// One of the strategies, after its test.
#[derive(Debug)]
pub struct Candidate<'a> {
    /// Its name.
    pub name: &'a str,
    /// Its return in each period, from [`ReplayResult::period_returns`](crate::ReplayResult::period_returns).
    pub returns: Vec<f64>,
    /// Its walk-forward windows, which have to be the same for all.
    pub walk_forward: Option<&'a WalkForwardReport>,
}

/// The strategy with the highest Sharpe ratio, and how far luck explains it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Highest {
    /// Its name.
    pub strategy: String,
    /// How many strategies were compared.
    pub tries: usize,
    /// The chance that it is better than the luckiest of `tries` without skill.
    pub deflated_sharpe: Option<f64>,
}

/// The strategy with the highest Sharpe ratio of each train window, held over the test window.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Choice {
    /// The strategy of each fold.
    pub chosen: Vec<String>,
    /// Mean return on the test windows (percent).
    pub avg_oos_return_pct: f64,
}

/// What the strategies come to together.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Together {
    /// The highest Sharpe ratio. `None` when no strategy traded.
    pub highest_sharpe: Option<Highest>,
    /// What choosing by the train windows came to. `None` without walk-forward windows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub walk_forward_choice: Option<Choice>,
    /// How often each came first (percent) when the same periods are drawn for all, in their order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monte_carlo_first_pct: Option<Vec<f64>>,
}

/// Compare `all`. The first `cold` periods are left out of the Sharpe ratios, because some strategies
/// were still getting ready. `draws` is how many random runs to make, and their seed.
#[must_use]
pub fn compare_candidates(
    all: &[Candidate<'_>],
    cold: usize,
    draws: Option<(usize, u64)>,
) -> Together {
    let name = |i: usize| all[i].name.to_string();
    let ready: Vec<Vec<f64>> = all
        .iter()
        .map(|c| c.returns.get(cold..).unwrap_or_default().to_vec())
        .collect();
    let highest_sharpe = best_of(&ready).map(|best| Highest {
        strategy: name(best.index),
        tries: best.tries,
        deflated_sharpe: best.deflated_sharpe,
    });
    let folds: Option<Vec<&WalkForwardReport>> = all.iter().map(|c| c.walk_forward).collect();
    let walk_forward_choice =
        folds
            .and_then(|reports| walk_forward_choice(&reports))
            .map(|choice| Choice {
                chosen: choice.chosen.into_iter().map(name).collect(),
                avg_oos_return_pct: choice.avg_oos_return_pct,
            });
    let monte_carlo_first_pct = draws.and_then(|(iterations, seed)| {
        // The first bar has no return yet, as in the summary of each strategy.
        let after_first = all.iter().map(|c| c.returns.get(1..).map(<[f64]>::to_vec));
        bootstrap_wins(&after_first.collect::<Option<Vec<_>>>()?, iterations, seed)
    });
    Together {
        highest_sharpe,
        walk_forward_choice,
        monte_carlo_first_pct,
    }
}

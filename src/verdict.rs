//! 6-pillar score for a stock (US or Indian), and the rule-based action that
//! goes with it.
//!
//! Six pillars (valuation, growth, balance sheet, smart money, analyst
//! consensus, technical trend) are each scored 0–100 from fixed rules over the
//! data StockWise fetched, and combined into a 0–100 composite. A pillar with
//! no data shows "no data" and is left out of the composite, and
//! `data_coverage` says how much of the model's input was present. The
//! action (BUY / WATCH / AVOID, or NO CALL) comes from `crate::action`, the
//! only place that decides one.

use crate::insights::{Impact, InsightCard};
use crate::market::AssetClass;
use crate::research::Research;
use colored::Colorize;

/// Printed under every score view.
pub const DISCLAIMER: &str = "Scores and actions are rule-based educational signals from StockWise's \
     published methodology, not personalised investment advice. StockWise is not a SEBI-registered \
     investment adviser or research analyst. You can lose money; decide for yourself.";

/// The composite is only shown when pillars holding at least this share of the
/// total weight have data.
const MIN_COMPOSITE_WEIGHT: f64 = 0.5;

/// Pillar weights, in display order. The composite and `--explain` both read
/// the weights from the pillars built from these.
const W_VALUATION: f64 = 0.20;
const W_GROWTH: f64 = 0.25;
const W_BALANCE: f64 = 0.15;
const W_OWNERSHIP: f64 = 0.15;
const W_ANALYST: f64 = 0.10;
const W_TECHNICAL: f64 = 0.15;

/// Descriptive band for one pillar score. It describes the score; it does not
/// tell the reader what to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Band {
    Strong,
    Moderate,
    Weak,
    NoData,
}

impl Band {
    pub fn of(score: Option<f64>) -> Self {
        match score {
            None => Band::NoData,
            Some(s) if s >= 65.0 => Band::Strong,
            Some(s) if s >= 45.0 => Band::Moderate,
            Some(_) => Band::Weak,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Band::Strong => "Strong",
            Band::Moderate => "Moderate",
            Band::Weak => "Weak",
            Band::NoData => "No data",
        }
    }

    fn painted(&self) -> String {
        let l = format!("{:<8}", self.label());
        match self {
            Band::Strong => l.green().bold().to_string(),
            Band::Moderate => l.yellow().bold().to_string(),
            Band::Weak => l.red().bold().to_string(),
            Band::NoData => l.dimmed().to_string(),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PillarScore {
    pub name: &'static str,
    /// 0 to 100, or `None` when none of the pillar's inputs were available.
    pub score: Option<f64>,
    /// Share of the composite, 0.0 to 1.0.
    pub weight: f64,
    pub band: Band,
    /// How many of the pillar's inputs had data.
    pub inputs_present: usize,
    pub inputs_possible: usize,
    pub summary: String,
}

/// How many pillars fall in each band.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct BandCounts {
    pub strong: usize,
    pub moderate: usize,
    pub weak: usize,
    pub no_data: usize,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct DecisionVerdict {
    pub symbol: String,
    pub name: String,
    pub price: f64,
    pub currency: String,
    /// Weighted composite of the pillars that have data, 0 to 100. `None` when
    /// too little data is available (see `note`).
    pub overall_score: Option<f64>,
    /// The composite at the documented fixed pillar weights, which the
    /// action is decided from: the investor profile may re-weight the score
    /// shown, but never the action (the same data gives the same action).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_score: Option<f64>,
    /// 0 to 100: how much of the model's input was present, weighted by pillar
    /// weight. Not a measure of how likely the score is to be right.
    pub data_coverage: f64,
    pub pillar_bands: BandCounts,
    pub pillars: Vec<PillarScore>,
    /// Plain statement of why the composite is missing, when it is.
    pub note: Option<String>,
    /// Facts from the data that raised pillar scores.
    pub bull_points: Vec<String>,
    /// Facts from the data that lowered pillar scores.
    pub bear_points: Vec<String>,
    pub next_catalyst: Option<String>,
    /// Data sources that failed while fetching, from the research bundle.
    pub warnings: Vec<String>,
    /// Profile-specific guardrail observations (neutral, non-advisory).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profile_notes: Vec<String>,
    /// Sources, as-of time, missing fields, warnings and coverage of the
    /// data behind the score (`provenance::Meta`).
    pub meta: crate::provenance::Meta,
    /// The rule-based action (`crate::action`), decided from this score.
    pub action: crate::action::Action,
    pub disclaimer: &'static str,
}

/// Collects the notes and the input count for one pillar while it is scored.
struct Builder {
    score: f64,
    notes: Vec<String>,
    present: usize,
    possible: usize,
}

impl Builder {
    fn new(base: f64, possible: usize) -> Self {
        Builder {
            score: base,
            notes: Vec::new(),
            present: 0,
            possible,
        }
    }

    fn add(&mut self, delta: f64, note: String) {
        self.score += delta;
        self.notes.push(note);
    }

    fn finish(self, name: &'static str, weight: f64, lo: f64, hi: f64) -> PillarScore {
        let score = (self.present > 0).then(|| self.score.clamp(lo, hi));
        PillarScore {
            name,
            score,
            weight,
            band: Band::of(score),
            inputs_present: self.present,
            inputs_possible: self.possible,
            summary: if self.present == 0 {
                "No data".to_string()
            } else if self.notes.is_empty() {
                "No strong signal either way".to_string()
            } else {
                self.notes.join(", ")
            },
        }
    }
}

fn no_data_pillar(name: &'static str, weight: f64, possible: usize, why: &str) -> PillarScore {
    PillarScore {
        name,
        score: None,
        weight,
        band: Band::NoData,
        inputs_present: 0,
        inputs_possible: possible,
        summary: why.to_string(),
    }
}

fn valuation(r: &Research) -> PillarScore {
    let mut b = Builder::new(50.0, 3);

    if let Some(peg) = r.fin.peg {
        b.present += 1;
        if peg > 0.0 && peg <= 1.0 {
            b.add(25.0, format!("Low PEG ({:.2}x)", peg));
        } else if peg > 0.0 && peg <= 1.5 {
            b.add(15.0, format!("Moderate PEG ({:.2}x)", peg));
        } else if peg >= 2.5 {
            b.add(-20.0, format!("Elevated PEG ({:.2}x)", peg));
        }
    }

    if r.fin.trailing_pe.is_some() || r.fin.forward_pe.is_some() {
        b.present += 1;
    }
    if let (Some(t_pe), Some(f_pe)) = (r.fin.trailing_pe, r.fin.forward_pe) {
        if t_pe > 0.0 && f_pe > 0.0 {
            let comp = (t_pe - f_pe) / t_pe;
            if comp >= 0.15 {
                b.add(
                    15.0,
                    format!("Forward P/E below trailing ({:.1}x vs {:.1}x)", f_pe, t_pe),
                );
            } else if comp <= -0.15 {
                b.add(-15.0, "Forward earnings expected to decline".into());
            }
        }
    } else if let Some(pe) = r.fin.trailing_pe {
        if pe > 0.0 && pe < 15.0 {
            b.add(15.0, format!("Low P/E multiple ({:.1}x)", pe));
        } else if pe > 50.0 {
            b.add(-15.0, format!("High P/E multiple ({:.1}x)", pe));
        }
    }

    // Sources drop a negative P/E, so a loss shows only as negative EPS.
    if r.fin.trailing_pe.is_none_or(|pe| pe <= 0.0)
        && r.fin
            .trailing_eps
            .or(r.quote.eps_trailing_twelve_months)
            .is_some_and(|e| e < 0.0)
    {
        // The loss stands in for the P/E input when no P/E was counted.
        if r.fin.trailing_pe.is_none() && r.fin.forward_pe.is_none() {
            b.present += 1;
        }
        b.add(-15.0, "Loss-making (negative EPS)".into());
    }

    if let Some(pb) = r.fin.pb {
        b.present += 1;
        if pb < 1.5 && r.fin.roe.unwrap_or(0.0) > 0.10 {
            b.add(10.0, format!("Low P/B ({:.1}x) with ROE above 10%", pb));
        }
    }
    b.finish("Valuation", W_VALUATION, 10.0, 95.0)
}

fn growth(r: &Research) -> PillarScore {
    let mut b = Builder::new(50.0, 4);

    if let Some(rg) = r.fin.revenue_growth {
        b.present += 1;
        if rg >= 0.15 {
            b.add(20.0, format!("Revenue growth {:+.1}%", rg * 100.0));
        } else if rg >= 0.06 {
            b.add(10.0, format!("Moderate revenue growth {:+.1}%", rg * 100.0));
        } else if rg < 0.0 {
            b.add(-20.0, format!("Revenue contraction {:+.1}%", rg * 100.0));
        }
    }

    if let Some(eg) = r.fin.earnings_growth {
        b.present += 1;
        if eg >= 0.20 {
            b.add(20.0, format!("Earnings growth {:+.1}%", eg * 100.0));
        } else if eg < -0.10 {
            b.add(-20.0, format!("Earnings decline {:+.1}%", eg * 100.0));
        }
    }

    if let Some(pm) = r.fin.profit_margin {
        b.present += 1;
        if pm >= 0.18 {
            b.add(10.0, format!("High net margin {:.1}%", pm * 100.0));
        } else if pm < 0.0 {
            b.add(-20.0, "Negative net margin".into());
        }
    }

    if let Some(roe) = r.fin.roe {
        b.present += 1;
        if roe >= 0.20 {
            b.add(10.0, format!("High ROE {:.1}%", roe * 100.0));
        }
    }
    b.finish("Growth & Profitability", W_GROWTH, 10.0, 95.0)
}

fn balance_sheet(r: &Research) -> PillarScore {
    let mut b = Builder::new(55.0, 2);

    if !r.is_financial() {
        if let Some(de) = r.fin.de {
            b.present += 1;
            if de < 0.0 {
                b.add(
                    -25.0,
                    format!("Negative shareholders' equity (debt-to-equity {:.1}%)", de),
                );
            } else if de <= 30.0 {
                b.add(25.0, format!("Low debt-to-equity ({:.1}%)", de));
            } else if de <= 80.0 {
                b.add(10.0, format!("Manageable leverage ({:.1}%)", de));
            } else if de >= 160.0 {
                b.add(-25.0, format!("High leverage ({:.1}%)", de));
            }
        }
        if let Some(cr) = r.fin.current_ratio {
            b.present += 1;
            if cr >= 1.5 {
                b.add(10.0, format!("Healthy working capital ({:.2}x)", cr));
            } else if cr < 1.0 {
                b.add(-15.0, "Current ratio under 1.0x".into());
            }
        }
    } else {
        // Debt ratios do not apply to banks and insurers: count as covered.
        b.present = b.possible;
        b.add(15.0, "Financial sector capital structure".into());
    }

    // The cut-off is US dollars; the amount is in the quote currency.
    if let Some(cash) = r.fin.total_cash
        && crate::market::approx_usd(cash, r.currency.as_deref())
            .is_some_and(|c| c > 10_000_000_000.0)
    {
        b.add(10.0, "Substantial cash reserves".into());
    }
    b.finish("Balance Sheet", W_BALANCE, 15.0, 95.0)
}

fn ownership(r: &Research) -> PillarScore {
    let mut b = Builder::new(50.0, 3);

    if r.holdings.len() >= 2 {
        b.present += 1;
        let n = r.holdings.len();
        if let (Some(fii_curr), Some(fii_prev)) = (r.holdings[n - 1].fii, r.holdings[n - 2].fii) {
            let d = fii_curr - fii_prev;
            if d >= 0.05 {
                b.add(
                    20.0,
                    format!("FII stake up ({:.2}% → {:.2}%)", fii_prev, fii_curr),
                );
            } else if d <= -0.05 {
                b.add(
                    -15.0,
                    format!("FII stake down ({:.2}% → {:.2}%)", fii_prev, fii_curr),
                );
            }
        }
        if let Some(false) = r.holdings[n - 1].pledged {
            b.add(10.0, "0% promoter pledge".into());
        } else if let Some(true) = r.holdings[n - 1].pledged {
            b.add(-20.0, "Promoter shares pledged".into());
        }
    }

    if r.fin.inst_pct.is_some() || r.fin.inst_net_buy_pct.is_some() {
        b.present += 1;
    }
    if let Some(inst_pct) = r.fin.inst_pct
        && inst_pct >= 0.70
    {
        b.add(15.0, format!("Institutions own {:.1}%", inst_pct * 100.0));
    }
    if let Some(net_buy) = r.fin.inst_net_buy_pct {
        if net_buy >= 0.015 {
            b.add(15.0, "Institutions net adding (6M)".into());
        } else if net_buy <= -0.015 {
            b.add(-15.0, "Institutions net reducing (6M)".into());
        }
    }

    if !r.insiders.is_empty() {
        b.present += 1;
    }
    let insider_buys: f64 = r
        .insiders
        .iter()
        .filter(|t| t.is_buy)
        .map(|t| t.value)
        .sum();
    let insider_sells: f64 = r
        .insiders
        .iter()
        .filter(|t| !t.is_buy)
        .map(|t| t.value)
        .sum();
    // Cut-offs are US dollars; trades are in the quote currency.
    let usd = |v: f64| crate::market::approx_usd(v, r.currency.as_deref()).unwrap_or(0.0);
    if usd(insider_buys) > 100_000.0 && insider_buys > insider_sells {
        b.add(15.0, "Recent insider open-market buying".into());
    } else if usd(insider_sells) > 5_000_000.0 && usd(insider_buys) < 50_000.0 {
        b.add(-10.0, "Insider selling observed".into());
    }
    b.finish("Smart Money & Ownership", W_OWNERSHIP, 10.0, 95.0)
}

fn analyst(r: &Research) -> PillarScore {
    let mut b = Builder::new(50.0, 2);

    if let Some(rec) = r.fin.rec_mean {
        b.present += 1;
        let note = format!("Analyst mean rating {:.1} of 5 (1 = most positive)", rec);
        if rec <= 1.75 {
            b.add(25.0, note);
        } else if rec <= 2.25 {
            b.add(15.0, note);
        } else if rec >= 3.5 {
            b.add(-20.0, note);
        }
    }

    if let Some(target) = r.fin.target_mean {
        b.present += 1;
        if let Some(p) = r.price()
            && p > 0.0
        {
            let upside = (target - p) / p;
            let note = format!(
                "Analyst mean price estimate is {:.0}% {} the current price (third-party data)",
                upside.abs() * 100.0,
                if upside >= 0.0 { "above" } else { "below" }
            );
            if upside >= 0.18 {
                b.add(25.0, note);
            } else if upside >= 0.08 {
                b.add(10.0, note);
            } else if upside <= -0.05 {
                b.add(-15.0, note);
            }
        }
    }
    b.finish("Analyst Consensus", W_ANALYST, 10.0, 95.0)
}

fn technical(r: &Research) -> PillarScore {
    let mut b = Builder::new(50.0, 2);

    if let (Some(p), Some(ma50), Some(ma200)) = (
        r.price(),
        r.quote.fifty_day_average,
        r.quote.two_hundred_day_average,
    ) {
        b.present += 1;
        if p > ma50 && ma50 > ma200 {
            b.add(25.0, "Price above 50-day above 200-day average".into());
        } else if p < ma50 && ma50 < ma200 {
            b.add(-25.0, "Price below 50-day below 200-day average".into());
        } else if p > ma200 {
            b.add(10.0, "Price above 200-day average".into());
        } else {
            b.add(-10.0, "Price below 200-day average".into());
        }
    }

    if r.prices.len() >= 20
        && let Some(rsi) = crate::technical::rsi(&r.prices.close, 14)
    {
        b.present += 1;
        if (45.0..=68.0).contains(&rsi) {
            b.add(15.0, format!("RSI {:.1} (mid range)", rsi));
        } else if rsi <= 32.0 {
            b.add(10.0, format!("RSI {:.1} (oversold zone)", rsi));
        } else if rsi >= 75.0 {
            b.add(-15.0, format!("RSI {:.1} (overbought zone)", rsi));
        }
    }
    b.finish("Technical Trend", W_TECHNICAL, 10.0, 95.0)
}

const NOT_EQUITY: &str = "Not applicable to this asset type";

/// The documented weights (docs/methodology.md), used for the action.
const STANDARD_WEIGHTS: [f64; 6] = [
    W_VALUATION,
    W_GROWTH,
    W_BALANCE,
    W_OWNERSHIP,
    W_ANALYST,
    W_TECHNICAL,
];

fn pillar_weights(profile: &crate::config::EffectiveProfile) -> [f64; 6] {
    use crate::config::{ProfileMode, RiskLevel};
    match (profile.mode, profile.risk) {
        (ProfileMode::Passive, _) | (ProfileMode::Active, RiskLevel::Low) => {
            [0.25, 0.20, 0.25, 0.15, 0.05, 0.10]
        }
        (ProfileMode::Active, RiskLevel::High) => [0.15, 0.30, 0.15, 0.10, 0.10, 0.20],
        (ProfileMode::Ultra, _) => [0.15, 0.25, 0.10, 0.15, 0.10, 0.25],
        (ProfileMode::Active, _) => [
            W_VALUATION,
            W_GROWTH,
            W_BALANCE,
            W_OWNERSHIP,
            W_ANALYST,
            W_TECHNICAL,
        ],
    }
}

fn build_profile_notes(r: &Research, profile: &crate::config::EffectiveProfile) -> Vec<String> {
    use crate::config::{ProfileMode, RiskLevel};
    let mut notes = Vec::new();
    let sc = crate::scorecard::generate_scorecard_report(r);

    match (profile.mode, profile.risk) {
        (ProfileMode::Passive, _) | (ProfileMode::Active, RiskLevel::Low) => {
            if let Some(beta) = r.fin.beta
                && beta > 1.2
            {
                notes.push(format!(
                    "Profile guardrail ({}): Beta {:.2} exceeds conservative threshold (1.20)",
                    profile.spec, beta
                ));
            }
            let tier = crate::market::CapTier::classify(
                &r.symbol,
                r.quote.market_cap,
                r.currency.as_deref(),
                None,
            );
            if matches!(
                tier,
                crate::market::CapTier::Small | crate::market::CapTier::Micro
            ) {
                notes.push(format!(
                    "Profile guardrail ({}): {} stock (configured max_smallcap_weight = {:.1}%)",
                    profile.spec,
                    tier.badge(),
                    profile.max_smallcap_weight
                ));
            }
            if !sc.altman.is_financial
                && let Some(de) = r.fin.de
                && de > 50.0
            {
                notes.push(format!(
                    "Profile guardrail ({}): Debt/Equity {:.0}% exceeds conservative 0.5x (50%) threshold",
                    profile.spec, de
                ));
            }
            if sc.piotroski.evaluated >= 6 && sc.piotroski.score < 7 {
                notes.push(format!(
                    "Profile guardrail ({}): Piotroski F-Score {}/{} is below conservative quality floor (7/9)",
                    profile.spec, sc.piotroski.score, sc.piotroski.evaluated
                ));
            }
            if sc.altman.zone == Some(crate::scorecard::AltmanZone::Distress)
                || sc.altman.z_double_prime_zone == Some(crate::scorecard::AltmanZone::Distress)
            {
                notes.push(format!(
                    "Profile guardrail ({}): Altman Z-Score is in the Distress Zone",
                    profile.spec
                ));
            }
            if !sc.altman.is_financial
                && r.fin.de.is_some_and(|de| de <= 50.0)
                && sc.piotroski.evaluated >= 6
                && sc.piotroski.score >= 7
            {
                notes.push(format!(
                    "Profile fit ({}): Low leverage (D/E {:.0}%) and Piotroski {}/{} meet conservative quality criteria",
                    profile.spec,
                    r.fin.de.unwrap_or(0.0),
                    sc.piotroski.score,
                    sc.piotroski.evaluated
                ));
            }
        }
        (ProfileMode::Active, RiskLevel::High) | (ProfileMode::Ultra, _) => {
            if sc.altman.zone == Some(crate::scorecard::AltmanZone::Distress)
                || sc.altman.z_double_prime_zone == Some(crate::scorecard::AltmanZone::Distress)
            {
                notes.push(format!(
                    "Forensic flag ({}): Altman Z-Score is in the Distress Zone",
                    profile.spec
                ));
            }
            if r.holdings.last().and_then(|h| h.pledged) == Some(true) {
                notes.push(format!(
                    "Forensic flag ({}): Promoter shareholding includes pledged shares",
                    profile.spec
                ));
            }
            if let Some(rg) = r.fin.revenue_growth
                && rg < -0.05
            {
                notes.push(format!(
                    "Forensic flag ({}): Revenue contracted {:.1}% YoY",
                    profile.spec,
                    rg * 100.0
                ));
            }
            if let (Some(p), Some(hi)) = (r.price(), r.quote.fifty_two_week_high)
                && hi > 0.0
            {
                let dist_pct = (p - hi) / hi * 100.0;
                if dist_pct >= -5.0 {
                    notes.push(format!(
                        "Momentum note ({}): Price is {:.1}% from 52-week high ({:.2})",
                        profile.spec,
                        dist_pct.abs(),
                        hi
                    ));
                }
            }
        }
        (ProfileMode::Active, _) => {}
    }

    notes
}

/// The six pillars of `r`, unweighted. Crypto, FX and indices have no
/// earnings, balance sheet, owners or analysts: only the trend is scored.
fn pillars_of(r: &Research, equity: bool) -> Vec<PillarScore> {
    if equity {
        vec![
            valuation(r),
            growth(r),
            balance_sheet(r),
            ownership(r),
            analyst(r),
            technical(r),
        ]
    } else {
        vec![
            no_data_pillar("Valuation", W_VALUATION, 3, NOT_EQUITY),
            no_data_pillar("Growth & Profitability", W_GROWTH, 4, NOT_EQUITY),
            no_data_pillar("Balance Sheet", W_BALANCE, 2, NOT_EQUITY),
            no_data_pillar("Smart Money & Ownership", W_OWNERSHIP, 3, NOT_EQUITY),
            no_data_pillar("Analyst Consensus", W_ANALYST, 2, NOT_EQUITY),
            technical(r),
        ]
    }
}

/// The action's composite at `now`: the documented fixed weights, over
/// pillars scored on the last completed session while the exchange trades
/// (`action::completed_research`: no live price, no unfinished bar, and the
/// averages from completed closes). `pillars` are `r`'s own, reused when
/// the session is not trading.
fn action_score_at(
    r: &Research,
    pillars: &[PillarScore],
    class: AssetClass,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<f64> {
    let completed = crate::action::completed_research(r, now);
    let session = match &completed {
        std::borrow::Cow::Borrowed(_) => pillars.to_vec(),
        std::borrow::Cow::Owned(c) => pillars_of(c, class == AssetClass::Stock),
    };
    let standard: Vec<PillarScore> = session
        .into_iter()
        .zip(STANDARD_WEIGHTS)
        .map(|(p, w)| PillarScore { weight: w, ..p })
        .collect();
    composite(&standard, &completed, class).0
}

/// Compute the 6-pillar score for one symbol using the active investor profile.
pub fn generate_verdict(r: &Research, cards: &[InsightCard]) -> DecisionVerdict {
    generate_verdict_with_profile(r, cards, &crate::config::effective_profile())
}

/// Compute the 6-pillar score for one symbol under a specific investor profile.
pub fn generate_verdict_with_profile(
    r: &Research,
    cards: &[InsightCard],
    profile: &crate::config::EffectiveProfile,
) -> DecisionVerdict {
    generate_verdict_for(r, cards, profile, crate::action::Horizon::Long)
}

/// The 6-pillar score and the action for `horizon`.
pub fn generate_verdict_for(
    r: &Research,
    cards: &[InsightCard],
    profile: &crate::config::EffectiveProfile,
    horizon: crate::action::Horizon,
) -> DecisionVerdict {
    let price = r.price().unwrap_or(0.0);
    let class = AssetClass::of(&r.symbol);
    let equity = class == AssetClass::Stock;

    let mut pillars = pillars_of(r, equity);

    let weights = pillar_weights(profile);
    for (p, &w) in pillars.iter_mut().zip(weights.iter()) {
        p.weight = w;
    }

    let (overall_score, note) = composite(&pillars, r, class);
    let data_coverage = coverage(&pillars);
    let action_score = action_score_at(r, &pillars, class, chrono::Utc::now());

    let mut counts = BandCounts::default();
    for p in &pillars {
        match p.band {
            Band::Strong => counts.strong += 1,
            Band::Moderate => counts.moderate += 1,
            Band::Weak => counts.weak += 1,
            Band::NoData => counts.no_data += 1,
        }
    }

    let drivers = |impact: Impact| -> Vec<String> {
        cards
            .iter()
            .filter(|c| c.impact == impact)
            .take(4)
            .map(|c| format!("{}: {}", c.title, c.description))
            .collect()
    };

    let next_catalyst = if let Some(ed) = r.calendar.next_earnings {
        let date_str = chrono::DateTime::from_timestamp(ed, 0)
            .map(|d| d.format("%d %b %Y").to_string())
            .unwrap_or_default();
        Some(format!("Quarterly earnings release on {}", date_str))
    } else if let Some(xd) = r.calendar.ex_dividend {
        let date_str = chrono::DateTime::from_timestamp(xd, 0)
            .map(|d| d.format("%d %b %Y").to_string())
            .unwrap_or_default();
        Some(format!("Ex-dividend date on {}", date_str))
    } else {
        None
    };

    let profile_notes = if equity {
        build_profile_notes(r, profile)
    } else {
        Vec::new()
    };

    let currency = r.currency.clone().unwrap_or_else(|| "USD".into());
    let mut v = DecisionVerdict {
        symbol: r.symbol.clone(),
        name: r.name.clone(),
        price,
        action: crate::action::Action::undecided(&currency),
        currency,
        overall_score,
        action_score,
        data_coverage,
        pillar_bands: counts,
        pillars,
        note,
        bull_points: drivers(Impact::Positive),
        bear_points: drivers(Impact::Negative),
        next_catalyst,
        warnings: r.warnings.clone(),
        profile_notes,
        meta: r.meta.clone(),
        disclaimer: DISCLAIMER,
    };
    v.action = crate::action::for_research(r, &v, profile, horizon, None);
    v
}

/// Re-decide the action as a holding (`portfolio` has the stock).
pub fn set_holding(
    v: &mut DecisionVerdict,
    r: &Research,
    profile: &crate::config::EffectiveProfile,
    holding: crate::action::HoldingContext,
) {
    v.action = crate::action::for_research(r, v, profile, v.action.horizon, Some(holding));
}

/// Weighted mean over the pillars that have data (weights rescaled), or `None`
/// with the reason when they hold less than half of the total weight.
fn composite(
    pillars: &[PillarScore],
    r: &Research,
    class: AssetClass,
) -> (Option<f64>, Option<String>) {
    let scored: Vec<&PillarScore> = pillars.iter().filter(|p| p.score.is_some()).collect();
    let weight: f64 = scored.iter().map(|p| p.weight).sum();
    let total: f64 = pillars.iter().map(|p| p.weight).sum();
    if scored.is_empty() || weight < MIN_COMPOSITE_WEIGHT * total {
        let why = match class {
            AssetClass::Stock => format!(
                "Not enough data for a composite score: {} of {} pillars have data.",
                scored.len(),
                pillars.len()
            ),
            _ => format!(
                "Not enough data for a composite score: {} is not a stock, so only the technical trend is scored.",
                r.symbol
            ),
        };
        return (None, Some(why));
    }
    let sum: f64 = scored
        .iter()
        .map(|p| p.score.unwrap_or(0.0) * p.weight)
        .sum();
    (Some(sum / weight), None)
}

/// `Σ weight × inputs present ÷ inputs possible`, as a percentage.
fn coverage(pillars: &[PillarScore]) -> f64 {
    let total: f64 = pillars.iter().map(|p| p.weight).sum();
    if total <= 0.0 {
        return 0.0;
    }
    let got: f64 = pillars
        .iter()
        .filter(|p| p.inputs_possible > 0)
        .map(|p| p.weight * p.inputs_present as f64 / p.inputs_possible as f64)
        .sum();
    got / total * 100.0
}

/// Terminal visual score bar e.g. [████████░░] 78/100
fn score_bar(score: f64) -> String {
    let filled_len = ((score / 100.0) * 10.0).round() as usize;
    let filled = "█".repeat(filled_len.min(10));
    let empty = "░".repeat(10 - filled_len.min(10));
    if score >= 65.0 {
        format!("{}{}", filled.green(), empty.dimmed())
    } else if score >= 45.0 {
        format!("{}{}", filled.yellow(), empty.dimmed())
    } else {
        format!("{}{}", filled.red(), empty.dimmed())
    }
}

/// "Strong on 3 · Moderate on 2 · Weak on 1" plus a no-data count when needed.
fn band_summary(c: &BandCounts) -> String {
    let mut parts = vec![
        format!("Strong on {}", c.strong),
        format!("Moderate on {}", c.moderate),
        format!("Weak on {}", c.weak),
    ];
    if c.no_data > 0 {
        parts.push(format!("no data on {}", c.no_data));
    }
    parts.join(" · ")
}

fn composite_line(v: &DecisionVerdict) -> String {
    match v.overall_score {
        Some(s) => format!("{:.0}/100  {}", s, score_bar(s)),
        None => "not available".dimmed().to_string(),
    }
}

macro_rules! outln {
    ($o:expr, $($arg:tt)*) => {{
        use std::fmt::Write as _;
        let _ = writeln!($o, $($arg)*);
    }};
}

/// Compact score block for the bare-symbol snapshot and `deep`.
pub fn print_snapshot(v: &DecisionVerdict, symbol_hint: &str) {
    print!("{}", render_snapshot(v, symbol_hint));
}

/// [`print_snapshot`] as a string: the action, then the score block.
pub fn render_snapshot(v: &DecisionVerdict, symbol_hint: &str) -> String {
    let mut o = render_action(&v.action);
    o.push_str(&render_snapshot_body(v, symbol_hint));
    o
}

/// The score block alone, for views that print the action at the top.
pub fn print_snapshot_body(v: &DecisionVerdict, symbol_hint: &str) {
    print!("{}", render_snapshot_body(v, symbol_hint));
}

/// [`print_snapshot_body`] as a string.
pub fn render_snapshot_body(v: &DecisionVerdict, symbol_hint: &str) -> String {
    let mut o = String::new();
    outln!(
        o,
        "  Composite score: {}  (data coverage {:.0}%)",
        composite_line(v),
        v.data_coverage
    );
    let pillars: Vec<String> = v
        .pillars
        .iter()
        .map(|p| match p.score {
            Some(s) => format!("{} {:.0}", p.name, s),
            None => format!("{} no data", p.name),
        })
        .collect();
    outln!(o, "  {}", band_summary(&v.pillar_bands));
    outln!(o, "  {}", pillars.join(" · ").dimmed());
    if let Some(n) = &v.note {
        outln!(o, "  {}", n.dimmed());
    }
    for pn in &v.profile_notes {
        outln!(o, "  {} {}", "•".cyan(), pn);
    }
    outln!(
        o,
        "  {}",
        format!(
            "Run `stockwise verdict {symbol_hint}` for the breakdown. {}",
            v.disclaimer
        )
        .dimmed()
        .italic()
    );
    outln!(o, "  {}", v.meta.footer().dimmed());
    o
}

/// The action block: the `ACTION:` headline in colour, then its reasons,
/// size hint, tax note and disclaimer.
pub fn render_action(a: &crate::action::Action) -> String {
    use crate::action::Kind;
    let plain = a.render("  ");
    let mut lines = plain.lines();
    let head = lines.next().unwrap_or_default();
    let head = match a.kind {
        Kind::Buy | Kind::Add => head.green().bold().to_string(),
        Kind::Avoid | Kind::Exit => head.red().bold().to_string(),
        Kind::Trim | Kind::Watch => head.yellow().bold().to_string(),
        Kind::Hold => head.cyan().bold().to_string(),
        Kind::NoCall => head.dimmed().bold().to_string(),
    };
    let mut o = format!("{head}\n");
    for l in lines {
        if l.trim_start().starts_with("Methodology") {
            o.push_str(&format!("{}\n", l.dimmed().italic()));
        } else {
            o.push_str(l);
            o.push('\n');
        }
    }
    o
}

/// Print the 6-pillar score card in the terminal.
pub fn print_verdict(v: &DecisionVerdict) {
    print_verdict_with(v, false);
}

/// Print the 6-pillar score card, optionally with the `--explain` notes.
pub fn print_verdict_with(v: &DecisionVerdict, explain: bool) {
    print!("{}", render_verdict(v, explain));
}

/// [`print_verdict_with`] as a string.
pub fn render_verdict(v: &DecisionVerdict, explain: bool) -> String {
    let mut o = String::new();
    let csym = if v.currency == "INR" { "₹" } else { "$" };
    let border = "═".repeat(64);
    let subline = "─".repeat(64);

    o.push('\n');
    o.push_str(&render_action(&v.action));
    outln!(o, "{}", border.cyan());
    outln!(o, "  6-PILLAR SCORE: {} ({})", v.symbol.bold(), v.name);
    outln!(o, "  Current Price: {}{:.2}", csym, v.price);
    outln!(o, "{}", border.cyan());

    outln!(o, "\n  Composite score:  {}", composite_line(v));
    outln!(o, "  Data coverage:    {:.0}%", v.data_coverage);
    outln!(o, "  Pillars:          {}", band_summary(&v.pillar_bands));
    if let Some(n) = &v.note {
        outln!(o, "  {}", n.yellow());
    }

    outln!(
        o,
        "\n  {}",
        "PILLAR SCORES (weight in composite)".bold().yellow()
    );
    outln!(o, "  {}", subline.dimmed());
    for p in &v.pillars {
        let score = match p.score {
            Some(s) => format!("{:>3.0}/100 {}", s, score_bar(s)),
            None => format!("{:>7} {}", "—", "░".repeat(10).dimmed()),
        };
        outln!(
            o,
            "  {:<24} {:>3.0}%  {} {}  {}",
            p.name.bold(),
            p.weight * 100.0,
            score,
            p.band.painted(),
            p.summary.dimmed()
        );
    }

    if !v.warnings.is_empty() {
        outln!(o, "\n  {}", "DATA NOTES".bold().yellow());
        outln!(o, "  {}", subline.dimmed());
        for w in &v.warnings {
            outln!(o, "  {} {}", "!".yellow(), w);
        }
    }

    if !v.bull_points.is_empty() {
        outln!(o, "\n  {}", "POSITIVE DRIVERS IN THE DATA".bold().green());
        outln!(o, "  {}", subline.dimmed());
        for b in &v.bull_points {
            outln!(o, "  {} {}", "✔".green(), b);
        }
    }

    if !v.bear_points.is_empty() {
        outln!(o, "\n  {}", "RISKS IN THE DATA".bold().red());
        outln!(o, "  {}", subline.dimmed());
        for b in &v.bear_points {
            outln!(o, "  {} {}", "✖".red(), b);
        }
    }

    if !v.profile_notes.is_empty() {
        outln!(o, "\n  {}", "PROFILE GUARDRAILS & NOTES".bold().cyan());
        outln!(o, "  {}", subline.dimmed());
        for pn in &v.profile_notes {
            outln!(o, "  {} {}", "•".cyan(), pn);
        }
    }

    if let Some(cat) = &v.next_catalyst {
        outln!(
            o,
            "\n  {} Next scheduled event: {}",
            "◆".magenta().bold(),
            cat.bold()
        );
    }

    if explain {
        outln!(
            o,
            "\n  {}",
            "HOW TO READ THIS SCORE (--explain)".bold().cyan()
        );
        outln!(o, "  {}", subline.dimmed());
        for line in explain_lines(v) {
            outln!(o, "  {}", line);
        }
    }

    outln!(o, "\n  {}", v.meta.footer().dimmed());
    outln!(o, "\n  {}\n", v.disclaimer.dimmed().italic());
    o
}

/// The `--explain` text. The weights come from the pillars themselves, so they
/// cannot drift from the composite.
pub fn explain_lines(v: &DecisionVerdict) -> Vec<String> {
    let weights: Vec<String> = v
        .pillars
        .iter()
        .map(|p| format!("{} {:.0}%", p.name, p.weight * 100.0))
        .collect();
    vec![
        format!(
            "• Composite (0–100): weighted average of the pillar scores: {}.",
            weights.join(", ")
        ),
        format!(
            "  A pillar with no data is left out and the other weights are rescaled. The composite is shown only when pillars with data make up at least {:.0}% of the weight.",
            MIN_COMPOSITE_WEIGHT * 100.0
        ),
        "• Pillar score: 50 is neutral. Each rule moves it up or down by a fixed amount, e.g. a low PEG adds 25, and the result is kept between 10 and 95.".to_string(),
        "• Bands: Strong is 65 and above, Moderate is 45 to 64, Weak is below 45.".to_string(),
        "• Data coverage: for each pillar, the share of its inputs that had data, weighted by the pillar weight. Inputs are PEG, P/E and P/B (valuation); revenue growth, earnings growth, net margin and ROE (growth); debt-to-equity and current ratio (balance sheet); shareholding history, institutional ownership and insider trades (smart money); analyst mean rating and mean price estimate (analyst); 50/200-day averages and 20+ price bars (technical).".to_string(),
        "• Failed data sources lower coverage and are listed under DATA NOTES.".to_string(),
        "• Scores describe the data. They are not a prediction and not a recommendation.".to_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::testing::assert_action_well_formed;
    use crate::insights::generate_rich_insights;
    use crate::research::{Holding, InsiderTxn, Research};

    /// A stock with every input the model reads.
    fn full_stock() -> Research {
        let mut r = Research::default();
        r.symbol = "AAPL".into();
        r.name = "Apple Inc.".into();
        r.currency = Some("USD".into());
        r.quote.regular_market_price = Some(200.0);
        r.quote.fifty_day_average = Some(190.0);
        r.quote.two_hundred_day_average = Some(180.0);
        r.fin.peg = Some(0.85);
        r.fin.trailing_pe = Some(28.0);
        r.fin.forward_pe = Some(22.0);
        r.fin.pb = Some(1.2);
        r.fin.revenue_growth = Some(0.18);
        r.fin.earnings_growth = Some(0.24);
        r.fin.profit_margin = Some(0.25);
        r.fin.roe = Some(0.35);
        r.fin.de = Some(40.0);
        r.fin.current_ratio = Some(1.8);
        r.fin.inst_pct = Some(0.75);
        r.fin.rec_mean = Some(1.6);
        r.fin.target_mean = Some(240.0);
        r.holdings = vec![
            Holding {
                date: chrono::NaiveDate::from_ymd_opt(2025, 3, 31).unwrap(),
                promoter: None,
                fii: Some(20.0),
                dii: None,
                mf: None,
                retail: None,
                pledged: Some(false),
            },
            Holding {
                date: chrono::NaiveDate::from_ymd_opt(2025, 6, 30).unwrap(),
                promoter: None,
                fii: Some(21.0),
                dii: None,
                mf: None,
                retail: None,
                pledged: Some(false),
            },
        ];
        r.insiders = vec![InsiderTxn {
            ts: 0,
            name: "A".into(),
            relation: "Director".into(),
            is_buy: true,
            shares: 1000.0,
            value: 500_000.0,
        }];
        let closes: Vec<f64> = (0..60)
            .map(|i| 150.0 + i as f64 * 0.8 + (i % 3) as f64)
            .collect();
        r.prices.close = closes.clone();
        r.prices.high = closes.iter().map(|c| c + 1.0).collect();
        r.prices.low = closes.iter().map(|c| c - 1.0).collect();
        r.prices.open = closes.clone();
        r.prices.volume = vec![1000.0; 60];
        r
    }

    #[test]
    fn full_data_scores_well_with_high_coverage() {
        let r = full_stock();
        let cards = generate_rich_insights(&r);
        let v = generate_verdict(&r, &cards);
        assert!(v.overall_score.unwrap() >= 70.0, "{:?}", v.overall_score);
        assert!(v.data_coverage > 80.0, "coverage {}", v.data_coverage);
        assert_eq!(v.pillar_bands.no_data, 0);
        assert!(v.note.is_none());
    }

    #[test]
    fn negative_equity_and_losses_lower_their_pillars() {
        let base = full_stock();
        let cards = generate_rich_insights(&base);
        let v0 = generate_verdict(&base, &cards);
        let pillar = |v: &DecisionVerdict, name: &str| {
            v.pillars
                .iter()
                .find(|p| p.name == name)
                .and_then(|p| p.score)
                .unwrap()
        };
        let mut r = full_stock();
        r.fin.de = Some(-300.0);
        let v = generate_verdict(&r, &generate_rich_insights(&r));
        assert!(pillar(&v, "Balance Sheet") < pillar(&v0, "Balance Sheet"));
        assert!(
            v.pillars
                .iter()
                .any(|p| p.summary.contains("Negative shareholders' equity")),
            "{:?}",
            v.pillars
        );

        let mut r = full_stock();
        r.fin.trailing_pe = None;
        r.fin.forward_pe = None;
        r.fin.trailing_eps = Some(-5.0);
        let loss = generate_verdict(&r, &generate_rich_insights(&r));
        r.fin.trailing_eps = None;
        r.quote.eps_trailing_twelve_months = None;
        let unknown = generate_verdict(&r, &generate_rich_insights(&r));
        assert!(pillar(&loss, "Valuation") < pillar(&unknown, "Valuation"));
        // With no other valuation input, the loss alone still scores it.
        let mut r = full_stock();
        r.fin.trailing_pe = None;
        r.fin.forward_pe = None;
        r.fin.peg = None;
        r.fin.pb = None;
        r.fin.trailing_eps = Some(-5.0);
        let only_loss = generate_verdict(&r, &generate_rich_insights(&r));
        let v = only_loss
            .pillars
            .iter()
            .find(|p| p.name == "Valuation")
            .unwrap();
        assert!(v.score.is_some_and(|s| s < 50.0), "{v:?}");
    }

    #[test]
    fn the_action_score_reads_only_the_completed_session() {
        let mut r = full_stock();
        r.symbol = "TEST.NS".into();
        r.currency = Some("INR".into());
        // 60 sessions to 2026-11-27, the last one still trading (crashing).
        let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 29).unwrap();
        r.prices.dates = (0..r.prices.close.len() as i64)
            .map(|k| start + chrono::Duration::days(k))
            .collect();
        *r.prices.dates.last_mut().unwrap() =
            chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        *r.prices.close.last_mut().unwrap() = 120.0;
        *r.prices.low.last_mut().unwrap() = 119.0;
        r.quote.regular_market_price = Some(120.0);
        r.quote.regular_market_previous_close = Some(r.prices.close[r.prices.close.len() - 2]);
        let ist = |h: u32| {
            crate::clock::at(
                crate::market::Market::In,
                chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap(),
                chrono::NaiveTime::from_hms_opt(h, 0, 0).unwrap(),
            )
        };
        let (live, closed) = (ist(11), ist(16));
        let stock = AssetClass::Stock;
        let a_live = action_score_at(&r, &pillars_of(&r, true), stock, live);
        // The same as scoring the completed session itself...
        let c = crate::action::completed_research(&r, live).into_owned();
        assert_eq!(
            c.quote.fifty_day_average,
            crate::technical::sma(&c.prices.close, 50),
            "the averages come from completed closes"
        );
        let expect = action_score_at(&c, &pillars_of(&c, true), stock, closed);
        assert_eq!(a_live, expect);
        // ...and not what the live crash would give.
        let naive = action_score_at(&r, &pillars_of(&r, true), stock, closed);
        assert_ne!(a_live, naive);
        // A live-inflated 200-day average on the quote, which 59 closes
        // cannot replace, is left out rather than scored.
        let mut inflated = r.clone();
        inflated.quote.two_hundred_day_average = Some(50.0);
        assert_eq!(
            action_score_at(&inflated, &pillars_of(&inflated, true), stock, live),
            a_live
        );
        assert_eq!(
            crate::action::completed_research(&inflated, live)
                .quote
                .two_hundred_day_average,
            None
        );
    }

    #[test]
    fn the_action_never_falls_back_to_the_profile_weighted_score() {
        let r = full_stock();
        let mut v = generate_verdict(&r, &generate_rich_insights(&r));
        assert!(v.action_score.is_some());
        let today = chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        let i = crate::action::inputs_from_research(&r, &v, crate::action::Horizon::Long, today);
        assert_eq!(i.composite, v.action_score);
        // No fixed-weight composite: no composite, whatever the profile shows.
        v.action_score = None;
        let i = crate::action::inputs_from_research(&r, &v, crate::action::Horizon::Long, today);
        assert_eq!(i.composite, None);
    }

    #[test]
    fn empty_research_has_low_coverage_and_no_composite() {
        let v = generate_verdict(&Research::default(), &[]);
        assert!(v.data_coverage < 30.0, "coverage {}", v.data_coverage);
        assert_eq!(v.overall_score, None);
        assert!(v.note.as_deref().unwrap().contains("Not enough data"));
        assert!(v.pillars.iter().all(|p| p.band == Band::NoData));
    }

    #[test]
    fn coverage_follows_the_data_that_is_present() {
        let profile = crate::config::EffectiveProfile::default();
        let full = generate_verdict_with_profile(&full_stock(), &[], &profile).data_coverage;
        let mut r = full_stock();
        r.fin.peg = None;
        r.fin.trailing_pe = None;
        r.fin.forward_pe = None;
        r.fin.pb = None;
        r.fin.rec_mean = None;
        r.fin.target_mean = None;
        let less = generate_verdict_with_profile(&r, &[], &profile).data_coverage;
        assert!(less < full, "{less} should be below {full}");
        // Valuation (20%) and analyst (10%) lost all inputs.
        assert!((full - less - 30.0).abs() < 1.0, "{full} vs {less}");
    }

    #[test]
    fn pillar_without_data_is_left_out_of_composite() {
        let mut r = full_stock();
        r.fin.rec_mean = None;
        r.fin.target_mean = None;
        let v = generate_verdict(&r, &[]);
        let analyst = v
            .pillars
            .iter()
            .find(|p| p.name == "Analyst Consensus")
            .unwrap();
        assert_eq!(analyst.score, None);
        assert_eq!(analyst.band, Band::NoData);
        assert_eq!(v.pillar_bands.no_data, 1);
        let (sum, w) = v
            .pillars
            .iter()
            .filter_map(|p| p.score.map(|s| (s * p.weight, p.weight)))
            .fold((0.0, 0.0), |(a, b), (x, y)| (a + x, b + y));
        assert!((v.overall_score.unwrap() - sum / w).abs() < 1e-9);
    }

    #[test]
    fn crypto_and_fx_get_only_the_technical_pillar() {
        let profile = crate::config::EffectiveProfile::default();
        for sym in ["BTC-USD", "EURUSD=X", "^NSEI"] {
            let mut r = full_stock();
            r.symbol = sym.into();
            let v = generate_verdict_with_profile(&r, &generate_rich_insights(&r), &profile);
            assert_eq!(v.overall_score, None, "{sym}");
            let scored: Vec<_> = v.pillars.iter().filter(|p| p.score.is_some()).collect();
            assert_eq!(scored.len(), 1, "{sym}");
            assert_eq!(scored[0].name, "Technical Trend");
            assert!(v.note.as_deref().unwrap().contains("not a stock"));
            assert!(v.data_coverage <= 15.0 + 1e-9, "{sym}: {}", v.data_coverage);
        }
    }

    #[test]
    fn explain_weights_match_the_composite() {
        let profile = crate::config::EffectiveProfile::default();
        let v = generate_verdict_with_profile(&full_stock(), &[], &profile);
        let total: f64 = v.pillars.iter().map(|p| p.weight).sum();
        assert!((total - 1.0).abs() < 1e-9);
        let text = explain_lines(&v).join("\n");
        for (name, pct) in [
            ("Valuation", 20),
            ("Growth & Profitability", 25),
            ("Balance Sheet", 15),
            ("Smart Money & Ownership", 15),
            ("Analyst Consensus", 10),
            ("Technical Trend", 15),
        ] {
            assert!(
                text.contains(&format!("{name} {pct}%")),
                "{name} {pct}%\n{text}"
            );
        }
        assert!(!text.contains("Profitability (20%)"));
        // Every weight in the explain text is the weight the composite used.
        let expected: f64 = v.pillars.iter().map(|p| p.score.unwrap() * p.weight).sum();
        assert!((v.overall_score.unwrap() - expected).abs() < 1e-9);
    }

    #[test]
    fn bands_follow_thresholds() {
        assert_eq!(Band::of(Some(65.0)), Band::Strong);
        assert_eq!(Band::of(Some(64.9)), Band::Moderate);
        assert_eq!(Band::of(Some(45.0)), Band::Moderate);
        assert_eq!(Band::of(Some(44.9)), Band::Weak);
        assert_eq!(Band::of(None), Band::NoData);
    }

    #[test]
    fn json_has_scores_and_a_well_formed_action() {
        let r = full_stock();
        let v = generate_verdict(&r, &generate_rich_insights(&r));
        let json = serde_json::to_value(&v).unwrap();
        let obj = json.as_object().unwrap();
        for kept in [
            "symbol",
            "overall_score",
            "data_coverage",
            "pillars",
            "action",
            "disclaimer",
        ] {
            assert!(obj.contains_key(kept), "{kept} missing");
        }
        assert!(json["action"]["kind"].is_string());
        assert_action_well_formed(&json.to_string());
    }

    #[test]
    fn every_shape_of_data_gets_a_well_formed_action_first() {
        let mut shapes = vec![Research::default(), full_stock()];
        let mut bearish = full_stock();
        bearish.quote.regular_market_price = Some(100.0);
        bearish.fin.peg = Some(3.0);
        bearish.fin.revenue_growth = Some(-0.1);
        bearish.fin.earnings_growth = Some(-0.3);
        bearish.fin.profit_margin = Some(-0.05);
        bearish.fin.de = Some(200.0);
        bearish.fin.rec_mean = Some(4.0);
        bearish.fin.target_mean = Some(80.0);
        bearish.quote.fifty_day_average = Some(120.0);
        bearish.quote.two_hundred_day_average = Some(140.0);
        shapes.push(bearish);
        let mut crypto = full_stock();
        crypto.symbol = "BTC-USD".into();
        shapes.push(crypto);
        for r in shapes {
            let v = generate_verdict(&r, &generate_rich_insights(&r));
            assert_action_well_formed(&explain_lines(&v).join("\n"));
            assert_action_well_formed(&serde_json::to_string(&v).unwrap());
            let full = render_verdict(&v, true);
            assert_action_well_formed(&full);
            let snap = render_snapshot(&v, &r.symbol);
            assert_action_well_formed(&snap);
            // The action is the first thing printed.
            let first = |t: &str| {
                t.lines()
                    .find(|l| !l.trim().is_empty())
                    .unwrap_or_default()
                    .to_string()
            };
            assert!(first(&full).contains("ACTION: "), "{full}");
            assert!(first(&snap).contains("ACTION: "), "{snap}");
        }
    }

    #[test]
    fn disclaimer_names_the_limits() {
        let v = generate_verdict(&Research::default(), &[]);
        assert!(v.disclaimer.contains("rule-based educational signals"));
        assert!(v.disclaimer.contains("not a SEBI-registered"));
        assert!(v.disclaimer.contains("lose money"));
        assert_eq!(v.action.kind, crate::action::Kind::NoCall);
    }

    #[test]
    fn short_horizon_is_carried_into_the_action() {
        let profile = crate::config::EffectiveProfile::default();
        let r = full_stock();
        let v = generate_verdict_for(&r, &[], &profile, crate::action::Horizon::Short);
        assert_eq!(v.action.horizon, crate::action::Horizon::Short);
        assert_action_well_formed(&render_verdict(&v, false));
    }

    #[test]
    fn size_cutoffs_mean_the_same_in_any_currency() {
        // Only an insider trade, so the bonus shows in the pillar's score.
        let insider = |value: f64, cur: &str| {
            let mut r = Research::default();
            r.currency = Some(cur.into());
            r.insiders = vec![InsiderTxn {
                ts: 0,
                name: "A".into(),
                relation: "Director".into(),
                is_buy: true,
                shares: 1.0,
                value,
            }];
            ownership(&r).score
        };
        // A 1.5 lakh rupee (about $1,700) buy is nowhere near the $100,000
        // line, but 1,00,001 rupees used to clear a 1e5 line written for dollars.
        assert_eq!(insider(150_000.0, "INR"), insider(1_700.0, "USD"));
        assert_eq!(insider(150_000.0, "INR"), insider(0.0, "USD"));
        // ₹1 crore (about $114,000) is a real insider purchase; so is $114,000.
        assert_eq!(insider(10_000_000.0, "INR"), insider(114_000.0, "USD"));
        assert!(insider(114_000.0, "USD") > insider(1_700.0, "USD"));
        // Cash: ₹1,00,000 crore (about $11.4B) is substantial, ₹1,000 crore is not.
        let cash = |value: f64, cur: &str| {
            let mut r = full_stock();
            r.currency = Some(cur.into());
            r.fin.total_cash = Some(value);
            balance_sheet(&r).score
        };
        assert!(cash(1.0e12, "INR") > cash(1.0e10, "INR"));
        assert_eq!(cash(1.0e12, "INR"), cash(1.14e10, "USD"));
        // A currency with no rate gets no points either way.
        assert_eq!(cash(1.0e15, "XXX"), cash(1.0, "XXX"));
    }

    #[test]
    fn profile_modes_adjust_weights_and_emit_guardrail_notes() {
        let mut r = full_stock();
        r.fin.beta = Some(1.45);
        r.fin.de = Some(85.0);
        r.quote.market_cap = Some(500_000_000.0); // Small cap in USD (< $2B)
        r.quote.fifty_two_week_high = Some(205.0);
        if let Some(last) = r.holdings.last_mut() {
            last.pledged = Some(true);
        }

        let cfg = crate::config::ProfileConfig::default();
        for spec_str in [
            "passive",
            "active:low",
            "active:med",
            "active:high",
            "ultra",
        ] {
            let spec = crate::config::parse_profile_spec(spec_str).unwrap();
            let prof = crate::config::EffectiveProfile::from_parts(
                Some((spec, crate::config::Source::Flag)),
                None,
                &cfg,
            );
            let v = generate_verdict_with_profile(&r, &[], &prof);
            // The profile re-weights the score shown, never the action's.
            let standard =
                generate_verdict_with_profile(&r, &[], &crate::config::EffectiveProfile::default());
            assert_eq!(v.action_score, standard.action_score, "{spec_str}");
            assert!(v.action_score.is_some());
            let total_w: f64 = v.pillars.iter().map(|p| p.weight).sum();
            assert!((total_w - 1.0).abs() < 1e-9, "{spec_str}: {total_w}");
            assert_action_well_formed(&render_verdict(&v, true));
            assert_action_well_formed(&render_snapshot(&v, &r.symbol));
            for note in &v.profile_notes {
                assert_action_well_formed(note);
            }
            if matches!(spec_str, "passive" | "active:low") {
                assert!(
                    v.profile_notes.iter().any(|n| n.contains("Beta 1.45")),
                    "{:?}",
                    v.profile_notes
                );
                assert!(
                    v.profile_notes
                        .iter()
                        .any(|n| n.contains("max_smallcap_weight")),
                    "{:?}",
                    v.profile_notes
                );
            }
            if matches!(spec_str, "active:high" | "ultra") {
                assert!(
                    v.profile_notes.iter().any(|n| n.contains("pledged shares")),
                    "{:?}",
                    v.profile_notes
                );
                assert!(
                    v.profile_notes.iter().any(|n| n.contains("52-week high")),
                    "{:?}",
                    v.profile_notes
                );
            }
        }
    }
}

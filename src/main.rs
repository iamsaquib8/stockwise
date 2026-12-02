// StockWise is an application crate. The lints below are silenced deliberately:
// - dead_code: helpers, broker-response fields, and stubs kept for upcoming
//   ROADMAP features and to document the shape of deserialized API responses.
// - the clippy lints are stylistic/structural choices in chart rendering, data
//   alignment loops, and test fixtures — not correctness issues.
#![allow(dead_code)]
#![allow(clippy::field_reassign_with_default)]
#![allow(clippy::needless_range_loop)]
#![allow(clippy::type_complexity)]
#![allow(clippy::too_many_arguments)]
#![allow(clippy::if_same_then_else)]

mod action;
mod ai;
mod alerts;
mod api;
mod ask;
mod audit;
mod backtest;
mod backup;
mod benchmark;
mod bleed;
mod bonds;
mod brokers;
mod business_groups;
mod calendar;
mod charts;
mod checkup;
mod clock;
mod commands;
mod commodity;
mod conditions;
mod config;
mod connect;
mod continuity;
mod corp_actions;
mod crossmarket;
mod daemon;
mod daemon_status;
mod db;
mod derivatives;
mod digest;
mod display;
mod equity_comp;
mod events;
mod funds;
mod fx_history;
mod global_lists;
mod goals;
mod greeks;
mod gsec;
mod hot;
mod i18n;
mod income;
mod index_weights;
mod insider;
mod insights;
mod intraday;
mod ipo;
mod ipo_fallback;
mod ipo_log;
mod ipo_model;
mod ipo_verdict;
mod longterm;
mod lot_method;
mod market;
#[cfg(feature = "mcp")]
mod mcp;
mod money;
mod monitor;
mod netlog;
mod networth;
mod news;
mod nifty500;
mod notes;
mod notify;
mod offmarket;
mod onboarding;
mod output;
mod pagecache;
mod payoff;
mod picks;
mod picks_log;
mod pme;
mod portfolio;
mod portfolio_analysis;
mod practice;
mod provenance;
mod providers;
mod pta_export;
mod pulse;
mod rebalance;
mod research;
mod results;
mod scorecard;
mod screen_query;
mod selfupdate;
mod sellpreview;
#[cfg(feature = "server")]
mod server;
mod shadow;
mod simulator;
mod sp500;
mod store;
mod tax;
mod tax_ca;
mod tax_export;
mod tax_foreign;
mod tax_income;
mod tax_pool;
mod tax_reconcile;
mod tax_uk;
mod technical;
#[cfg(test)]
mod testutil;
mod tools;
mod trade_charges;
#[cfg(feature = "tui")]
mod tui;
mod verdict;
mod views;
mod watchlist;
mod wealth;
mod worker;
mod wrap;
mod xlsx;
mod xray;

use clap::parser::ValueSource;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use market::Market;
use output::Format;

/// Periods Yahoo Finance understands. Short periods give too few bars for
/// some indicators; those commands say so instead of guessing.
const PERIODS: [&str; 12] = [
    "1d", "5d", "1w", "1mo", "3mo", "6mo", "ytd", "1y", "2y", "5y", "10y", "max",
];

#[derive(Parser)]
#[command(
    name = "stockwise",
    version,
    about = "Stock market toolkit for your terminal — US and Indian markets",
    long_about = "StockWise — quotes, analysis, screeners, backtests, paper trading, and \
portfolio tracking for US and Indian (NSE/BSE) stocks, from your terminal.\n\n\
The Indian market is the default: `stockwise quote TCS` looks up TCS.NS. \
Use `-m us` (or set STOCKWISE_MARKET=us) for US stocks.\n\n\
Not financial advice. See DISCLAIMER.md.",
    after_help = "Examples:\n  \
stockwise quote RELIANCE TCS          Indian stocks (default market)\n  \
stockwise quote AAPL NVDA -m us       US stocks\n  \
stockwise deep HDFCBANK               everything about one stock\n  \
stockwise backtest INFY -s macd       test a strategy on history\n  \
stockwise quote AAPL -m us --json     machine-readable output\n  \
stockwise portfolio --csv > p.csv     spreadsheet-ready CSV\n\n\
Run `stockwise doctor` to check your setup, `stockwise config init` to set your own \
defaults, `stockwise <command> --help` for details, `stockwise --help-all` for every command."
)]
struct Cli {
    /// Market for bare tickers: `in` (India, adds .NS), `us`, `crypto`, `fx`, `commodity`, or an exchange: `uk`, `de`, `jp`, `hk`, `sg`, `ca`, `au`
    #[arg(
        short = 'm',
        long = "market",
        global = true,
        default_value = "in",
        env = "STOCKWISE_MARKET",
        ignore_case = true
    )]
    market: Market,

    /// Add an AI section to analysis commands (local Ollama unless STOCKWISE_AI_PROVIDER picks a cloud model)
    #[arg(
        long,
        global = true,
        env = "STOCKWISE_AI",
        value_parser = clap::builder::BoolishValueParser::new(),
        overrides_with = "no_ai"
    )]
    ai: bool,

    /// Turn the AI section off, even if STOCKWISE_AI or the config file turn it on
    #[arg(long, global = true, overrides_with = "ai")]
    no_ai: bool,

    /// Language for tables and messages: `en` or `hi` (Hindi). Default: your locale
    #[arg(
        long,
        global = true,
        env = "STOCKWISE_LANG",
        ignore_case = true,
        value_name = "LANG"
    )]
    lang: Option<i18n::Lang>,

    /// Currency bare crypto tickers are quoted in with `-m crypto` (BTC → BTC-INR)
    #[arg(
        long,
        global = true,
        env = "STOCKWISE_QUOTE_CURRENCY",
        default_value = "usd",
        value_name = "CODE",
        value_parser = parse_currency_code
    )]
    quote_currency: String,
    /// Portfolio to use: `default` (portfolio.json) or a name such as `long-term`
    #[arg(
        long,
        global = true,
        env = "STOCKWISE_PORTFOLIO",
        value_name = "NAME",
        value_parser = portfolio_name
    )]
    portfolio: Option<String>,

    /// Investor profile mode (`passive`, `active`, `active:low`, `active:med`, `active:high`, `ultra`)
    #[arg(
        long,
        global = true,
        env = "STOCKWISE_PROFILE",
        value_name = "MODE[:RISK]",
        value_parser = config::parse_profile_spec
    )]
    profile: Option<config::ProfileSpec>,

    /// Network diagnostics on stderr: each request's source, host, status and time (STOCKWISE_LOG=debug adds cache hits)
    #[arg(short = 'v', long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Commands,
}

fn portfolio_name(s: &str) -> Result<String, String> {
    portfolio::normalize_name(Some(s))
        .map(|n| n.unwrap_or_else(|| "default".into()))
        .map_err(|e| e.to_string())
}

#[derive(Subcommand)]
enum Commands {
    // ── Start here ──
    /// Real-time quote for one or more stocks
    #[command(alias = "q")]
    Quote {
        /// Tickers, e.g. RELIANCE TCS (India) or AAPL MSFT with -m us
        #[arg(required = true, num_args = 1..)]
        symbols: Vec<String>,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Everything about a stock in one command
    Deep {
        symbol: String,
        #[arg(short, long, default_value = "3mo", value_parser = PERIODS)]
        period: String,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Major market indices (US + India)
    Markets {
        #[command(flatten)]
        out: TableOutput,
        /// Add the largest cryptocurrencies (trade 24/7)
        #[arg(long)]
        crypto: bool,
        /// Add major currency pairs (USD/INR, EUR/USD, ...)
        #[arg(long)]
        fx: bool,
        /// Add each exchange's main index (FTSE 100, DAX, Nikkei, ...) with its session
        #[arg(long)]
        global: bool,
    },

    /// Markets + portfolio + watchlist + alerts on one screen
    #[command(alias = "d")]
    Dashboard,

    /// Find a ticker by company name
    Search {
        /// Company name or partial ticker, e.g. "tata motors"
        query: String,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Check your setup: data, network, providers, cache, AI, notifications, worker, MCP apps, profile
    Doctor {
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Background worker: live quotes, queued tasks, alerts, post-close sync
    Worker {
        #[command(subcommand)]
        action: WorkerAction,
    },

    /// Queued background jobs (screens, backtests, syncs) and their progress
    Tasks {
        #[command(subcommand)]
        action: Option<TasksAction>,
    },

    /// Inspect or clear the persistent response cache (`cache.db`)
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },

    /// First run: pick a market, import holdings, optionally connect an AI assistant
    Init {
        /// Holdings to import, as SOURCE:FILE (kite, groww, upstox, indmoney,
        /// cas), e.g. groww:holdings.csv. Repeatable.
        #[arg(long = "import", value_name = "SOURCE:FILE")]
        imports: Vec<String>,
        /// Skip the Claude / Cursor (MCP) step
        #[arg(long)]
        no_mcp: bool,
    },

    /// Switch the default market and/or the active portfolio; with no argument, show them
    #[command(after_help = "Examples:\n  \
stockwise use                 show the market and portfolio in use\n  \
stockwise use us              bare tickers now mean US stocks\n  \
stockwise use long-term       work on the `long-term` portfolio\n  \
stockwise use us-tech us --bind   bind a portfolio to a market\n\n\
-m and STOCKWISE_MARKET still win for a single command.")]
    Use {
        /// A market (`in`, `us`, `uk`, `crypto`, ...) and/or a portfolio name, in either order
        #[arg(value_name = "MARKET|PORTFOLIO", num_args = 0..=2)]
        targets: Vec<String>,
        /// Bind the portfolio to the market: picking the portfolio later picks the market too
        #[arg(long, conflicts_with = "unbind")]
        bind: bool,
        /// Remove the portfolio's market binding
        #[arg(long)]
        unbind: bool,
        #[command(flatten)]
        out: JsonOutput,
    },

    // ── Analysis ──
    /// Fundamental analysis with plain-English insights
    #[command(alias = "a")]
    Analyze {
        symbol: String,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Key events timeline, corporate disclosures & market reaction
    #[command(alias = "ev")]
    Events {
        symbol: String,
        #[arg(long, default_value = "90")]
        days: i64,
        #[arg(long)]
        ai: bool,
        #[command(flatten)]
        out: TableOutput,
    },

    /// INDmoney-style categorized impact cards (Growth, Valuation, Margins, Ownership, etc.)
    Insights {
        symbol: String,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Rule-based action (BUY / WATCH / AVOID, or ADD / HOLD / TRIM / EXIT for a holding) and
    /// the 6-pillar score (0-100) behind it
    Verdict {
        symbol: String,
        /// Explain each of the 6 scoring pillars and how the composite score works
        #[arg(long)]
        explain: bool,
        /// long (years) or short (weeks to months: tighter invalidation, 10-session review,
        /// BUY also needs the 50-day average and rising volume)
        #[arg(long, value_enum, ignore_case = true, default_value = "long")]
        horizon: picks::Horizon,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Fundamental accounting scorecards: Piotroski 9-Point F-Score and Altman Z-Score with full formula breakdown
    #[command(
        alias = "scorecard",
        alias = "score",
        alias = "f-score",
        alias = "z-score",
        args_conflicts_with_subcommands = true,
        after_help = "Examples:\n  \
stockwise fundamental score TCS          Piotroski F-Score and Altman Z-Score for TCS\n  \
stockwise score RELIANCE                 instant scorecard with full formula breakdown\n  \
stockwise scorecard INFY --json          machine-readable JSON output\n  \
stockwise score AAPL -m us               US equities support with SEC / Yahoo statements"
    )]
    Fundamental {
        #[command(subcommand)]
        action: Option<FundamentalCmd>,
        /// Symbol to score (when no subcommand is specified, e.g. `stockwise score TCS`)
        symbol: Option<String>,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
        /// Explain how to interpret the Piotroski 9-point F-Score and Altman Z-Score
        #[arg(long)]
        explain: bool,
    },

    /// Technical analysis (RSI, MACD, Bollinger Bands, ...)
    #[command(alias = "t")]
    Technical {
        symbol: String,
        #[arg(short, long, default_value = "3mo", value_parser = PERIODS)]
        period: String,
        /// Explain what RSI, MACD, Bollinger Bands, ADX and Stochastic measure
        #[arg(long)]
        explain: bool,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Price history with a terminal chart and volume bars
    History {
        symbol: String,
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
        /// Print every OHLCV bar as JSON instead of a chart
        #[arg(long, conflicts_with = "csv")]
        json: bool,
        /// Print every OHLCV bar as CSV instead of a chart
        #[arg(long)]
        csv: bool,
    },

    /// Charts for 1W, 1M, 3M and 1Y at once
    Chart { symbol: String },

    /// Compare stocks side by side
    #[command(alias = "c")]
    Compare {
        /// Two or more tickers
        #[arg(required = true, num_args = 2..)]
        symbols: Vec<String>,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Risk metrics: volatility, Sharpe, max drawdown, VaR
    Risk {
        symbol: String,
        /// History used for the metrics (daily bars; needs ~30+ trading days)
        #[arg(short, long, default_value = "1y", value_parser = PERIODS)]
        period: String,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Price correlation matrix between stocks
    #[command(alias = "corr")]
    Correlate {
        /// Two or more tickers
        #[arg(required = true, num_args = 2..)]
        symbols: Vec<String>,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Trend and momentum across timeframes at a glance
    #[command(alias = "mtf")]
    Timeframes { symbol: String },

    /// Returns over 1W, 1M, 3M, 6M, 1Y, 3Y, 5Y
    Returns {
        symbol: String,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Candlestick pattern detection
    Patterns {
        symbol: String,
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
    },

    /// Support & resistance levels (pivot points + Fibonacci)
    Support {
        symbol: String,
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
    },

    /// Fibonacci retracement levels (last 21, 63 and 126 trading days)
    Fibs {
        symbol: String,
        /// Ignored: `fibs` always reads a year of daily bars
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
    },

    /// Volume profile (OBV, A/D line, volume stats)
    #[command(alias = "vol")]
    Volume {
        symbol: String,
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
    },

    /// Detect price gaps (filled and unfilled)
    Gaps {
        symbol: String,
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
    },

    /// Stop-loss levels (ATR, percentage, Chandelier exit) and position sizing
    Stoploss {
        symbol: String,
        /// Your entry price (default: last price)
        #[arg(short, long)]
        entry: Option<f64>,
        /// Capital available for position sizing (in the stock's currency)
        #[arg(long, value_parser = capital)]
        capital: Option<f64>,
        /// Risk per trade as a percentage of capital (default: profile risk_per_trade, 1.0%)
        #[arg(long = "risk-pct", value_name = "PCT", value_parser = risk_pct_arg)]
        risk_pct: Option<f64>,
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
    },

    /// Trend projection with confidence bands (not a prediction)
    Forecast {
        /// Ticker or company name
        symbol: String,
        /// Days to project forward
        #[arg(short, long, default_value = "30")]
        days: usize,
        /// History used to fit the trend (needs at least 30 trading days)
        #[arg(short, long, default_value = "6mo", value_parser = PERIODS)]
        period: String,
    },

    /// What changed in your portfolio today and why, the market backdrop and a news feed
    #[command(after_help = "Examples:\n  \
stockwise today                 holdings by day impact, watchlist, news feed\n  \
stockwise today --days 3        news from the last three days\n  \
stockwise today --json")]
    Today {
        /// News and filings from the last N days
        #[arg(long, default_value = "2", value_parser = clap::value_parser!(u32).range(1..=14))]
        days: u32,
        /// Skip headlines and filings (faster)
        #[arg(long)]
        no_news: bool,
        /// Most feed items to show
        #[arg(long, default_value = "15")]
        limit: usize,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// What's hot: your hottest holdings and watchlist names, then the market
    #[command(after_help = "Examples:\n  \
stockwise hot                   your investments ranked by heat, then market lists\n  \
stockwise hot --cap small       small caps only\n  \
stockwise hot -m us --json\n\n\
Heat = |excess move| in σ + volume surge + fresh news/filing importance + a date\n\
within 3 days, scaled up by portfolio weight. Market lists: biggest moves, unusual\n\
volume (RVOL), gaps, 52-week highs/lows, news mentions, sectors, themes, FII/DII\n\
flows, bulk/block deals, F&O ban list, OI build-up and cross-market movers.")]
    Hot {
        /// Only this market-cap tier: all, mega, large, mid, small or micro
        #[arg(long, value_enum, ignore_case = true)]
        cap: Option<market::CapFilter>,
        /// India: an NSE index (nifty50 ... smallcap250) instead of the default list
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
        /// Rows per list
        #[arg(long, default_value = "8")]
        limit: usize,
        #[command(flatten)]
        out: JsonOutput,
    },

    // ── Market ──
    /// Top gainers and losers today
    Movers {
        /// India: an NSE index (nifty50 ... smallcap250), `bse` (main board) or `all` (every
        /// BSE stock) instead of the liquid stocks of BSE
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
        /// Only this market-cap tier: all, mega, large, mid, small or micro
        #[arg(long, value_enum, ignore_case = true)]
        cap: Option<market::CapFilter>,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Sector performance with bars, or one sector's members (India)
    Sectors {
        /// List this sector's member stocks (IT, Bank, Pharma, Auto, FMCG, Metal, Realty, Energy)
        name: Option<String>,
        /// Only members of this market-cap tier: all, mega, large, mid, small or micro
        #[arg(long, value_enum, ignore_case = true)]
        cap: Option<market::CapFilter>,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Market heatmap
    Heatmap {
        /// India: an NSE index (nifty50 ... smallcap250), `bse` (main board) or `all` (every
        /// BSE stock) instead of the liquid stocks of BSE
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
        /// Only this market-cap tier: all, mega, large, mid, small or micro
        #[arg(long, value_enum, ignore_case = true)]
        cap: Option<market::CapFilter>,
    },
    /// Fear & Greed style sentiment gauge: India VIX, Nifty 50 and midcaps with -m in;
    /// VIX, S&P 500 and small caps with -m us
    Sentiment,
    /// Trend, volatility, breadth and valuation of the market (readings, not a signal)
    Conditions {
        /// India: an NSE index (nifty50 ... smallcap250), `bse` (main board) or `all` (every
        /// BSE stock) instead of the liquid stocks of BSE
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Recent news headlines and exchange/SEC filings for a stock
    News {
        symbol: String,
        /// Only items from the last N days
        #[arg(long, default_value = "3", value_parser = clap::value_parser!(u32).range(1..=30))]
        days: u32,
        /// Most items to show
        #[arg(long, default_value = "15")]
        limit: usize,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Sector rotation — which sectors lead and lag
    Rotation,
    /// Compare two sectors head to head (e.g. IT Bank)
    Sectorcmp { sector1: String, sector2: String },
    /// Compare against industry peers
    Peers { symbol: String },
    /// Insider activity and analyst consensus
    Insider { symbol: String },
    /// Indian IPOs: a rule-based verdict per issue (APPLY, WAIT, AVOID...), subscription, valuation, allotment odds
    #[command(after_help = IPO_HELP, args_conflicts_with_subcommands = true)]
    Ipo {
        #[command(subcommand)]
        cmd: Option<IpoCmd>,
        /// IPO symbol or company name for the deep analysis (omit for the live board)
        symbol: Option<String>,
        /// Mainboard, SME or both
        #[arg(long, value_enum, ignore_case = true, default_value = "all")]
        board: IpoBoard,
        /// Money you could put in, to plan allotment odds: 50k, 2.5L, 12L, ...
        #[arg(long, value_parser = goal_amount)]
        capital: Option<f64>,
        /// Recently closed or listed issues to show on the board
        #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u32).range(1..=30))]
        recent: u32,
        /// RHP figures file to read (default: ipo/<SYMBOL>.toml in the data directory)
        #[arg(long)]
        rhp: Option<std::path::PathBuf>,
        /// Print a template of the RHP figures file and where to save it
        #[arg(long)]
        rhp_template: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Earnings overview for your portfolio and watchlist
    Earnings,
    /// Earnings momentum — accelerating vs decelerating
    Surprise {
        /// India: an NSE index (nifty50 ... smallcap250), `bse` (main board) or `all` (every
        /// BSE stock) instead of the liquid stocks of BSE
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
    },
    /// Quality vs growth quadrants
    Matrix {
        /// India: an NSE index (nifty50 ... smallcap250), `bse` (main board) or `all` (every
        /// BSE stock) instead of the liquid stocks of BSE
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
    },
    /// Stocks ranked against each other on value, quality, growth, trend and risk; `picks
    /// review` shows how past lists did
    #[command(args_conflicts_with_subcommands = true)]
    Picks {
        #[command(subcommand)]
        action: Option<PicksCmd>,
        /// India: an NSE index (nifty50 ... smallcap250), `bse` (main board) or `all` (every
        /// BSE stock) instead of the liquid stocks of BSE
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
        /// Only this market-cap tier, ranked within itself: all, mega, large, mid, small or micro
        #[arg(long, value_enum, ignore_case = true)]
        cap: Option<market::CapFilter>,
        /// How many of the highest scores to show (0 for all; the track record then keeps
        /// the default list)
        #[arg(long, default_value_t = picks::DEFAULT_TOP)]
        top: usize,
        /// Least market cap, in crore in India (default 500) and millions elsewhere (US
        /// default 1000); 0 turns the floor off
        #[arg(long)]
        min_mcap: Option<f64>,
        /// Least average value traded a day over three months, in crore in India (default 2)
        /// and millions elsewhere (US default 5); 0 turns the floor off
        #[arg(long)]
        min_adv: Option<f64>,
        /// long (years: value, quality, growth lead) or short (weeks to months: momentum,
        /// volume and risk lead)
        #[arg(long, value_enum, ignore_case = true, default_value = "long")]
        horizon: picks::Horizon,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Screen the market's stocks by a preset, a saved screen or a query such as
    /// "roce > 20 and pe < 25"
    #[command(after_help = "Examples:\n  \
stockwise screen growth                    a preset: undervalued, growth, dividend, momentum, bluechip\n  \
stockwise screen golden-cross              a setup or framework preset (`screen --fields` lists them)\n  \
stockwise screen magic-formula --limit 20  ranked by earnings yield plus ROCE (Greenblatt)\n  \
stockwise screen \"roce > 15 and pe > 0\" --rank quality-value\n  \
stockwise screen \"roce > 20 and pe < 25 and mcap > 5000\" --universe nifty500\n  \
stockwise screen \"pe < 15 and (dividend_yield > 2 or not above_200dma)\" --sort pe:asc --limit 20\n  \
stockwise screen quality                   a saved screen: [screens] quality = \"...\" in config.toml\n  \
stockwise screen --fields                  the fields a query can use, with their units\n\n\
Operators: < <= > >= = != and, or, not, parentheses. A stock that lacks a field the query\n\
uses is left out and counted, never guessed.")]
    Screen {
        /// A preset (undervalued, growth, dividend, momentum, bluechip, or a setup, framework or
        /// investor preset such as golden-cross or magic-formula), a saved screen from
        /// config.toml [screens], or a query such as "roce > 20 and pe < 25"
        #[arg(
            value_name = "SCREEN",
            required_unless_present = "fields",
            value_parser = screen_query::parse_arg
        )]
        screen: Option<screen_query::Spec>,
        /// India: an NSE index (nifty50 ... smallcap250), `bse` (main board) or `all` (every
        /// BSE stock) instead of the liquid stocks of BSE
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
        /// Only this market-cap tier: all, mega, large, mid, small or micro
        #[arg(long, value_enum, ignore_case = true)]
        cap: Option<market::CapFilter>,
        /// Order the matches by a field, largest first unless `:asc` (roce:desc, pe:asc)
        #[arg(long, value_name = "FIELD[:asc|desc]", value_parser = screen_query::Sort::parse)]
        sort: Option<screen_query::Sort>,
        /// Rank the matches by a framework instead: magic-formula (earnings yield + ROCE) or
        /// quality-value (ROCE + ROE + earnings yield + low P/B)
        #[arg(long, value_enum, ignore_case = true, conflicts_with = "sort")]
        rank: Option<screen_query::Framework>,
        /// Show at most N matches
        #[arg(
            long,
            value_name = "N",
            value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
        )]
        limit: Option<usize>,
        /// List the fields a query can use, with their units, and the saved screens
        #[arg(long, conflicts_with_all = ["screen", "universe", "cap", "sort", "rank", "limit"])]
        fields: bool,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Last 8-12 quarters (or fiscal years) of results with YoY, QoQ, TTM and beat/miss; --holdings or --universe for the season scoreboard
    #[command(after_help = "Examples:\n  \
stockwise results TCS                      Last 8 quarters with YoY, QoQ, OPM, TTM\n  \
stockwise results AAPL -m us --quarters 12 12 quarters, EPS vs consensus\n  \
stockwise results HDFCBANK --csv           Banks add NII and GNPA/NNPA when filed\n  \
stockwise results TCS --annual             Fiscal years: CFO/PAT, FCF, ROE, ROCE, CAGR\n  \
stockwise results --universe nifty50       Season scoreboard: aggregate YoY, beat/in-line/miss\n  \
stockwise results --holdings --json        Same for your holdings and watchlist")]
    Results {
        /// Ticker, e.g. TCS (India) or AAPL with -m us
        symbol: Option<String>,
        /// Quarters (or with --annual, fiscal years) to show
        #[arg(long, short = 'q', default_value_t = 8)]
        quarters: usize,
        /// Fiscal years instead of quarters
        #[arg(long)]
        annual: bool,
        /// Scoreboard over holdings and watchlist (`--portfolio NAME` picks which portfolio)
        #[arg(long, conflicts_with_all = ["symbol", "universe"])]
        holdings: bool,
        /// Scoreboard over an NSE index's members
        #[arg(long, value_enum, ignore_case = true, conflicts_with = "symbol")]
        universe: Option<market::Universe>,
        /// Scoreboard order
        #[arg(long, value_enum, ignore_case = true, default_value = "date")]
        sort: results::Sort,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Dividend yield, income projection and DRIP growth
    Dividends {
        symbol: String,
        #[command(flatten)]
        out: JsonOutput,
    },

    // ── Funds & F&O ──
    /// Mutual funds (AMFI NAVs): search, nav, history, sip, screen, overlap
    Mf {
        #[command(subcommand)]
        action: MfCmd,
    },

    /// Option chains with greeks, PCR, max pain and payoffs; `options SYMBOL` shows expected moves
    #[command(
        alias = "fno",
        args_conflicts_with_subcommands = true,
        subcommand_negates_reqs = true,
        after_help = "Examples:\n  \
stockwise options chain NIFTY             NSE index options, nearest expiry\n  \
stockwise options chain SENSEX            BSE index options (also BANKEX, SENSEX50, RELIANCE.BO)\n  \
stockwise options chain AAPL -m us -n 5   US options from Yahoo, 5 strikes each side\n  \
stockwise options pcr BANKNIFTY           put/call ratio and open-interest walls\n  \
stockwise options maxpain RELIANCE -e 2026-10-27\n  \
stockwise options oi NIFTY                open-interest analytics and institutional build-up\n  \
stockwise options payoff NIFTY --strategy iron-condor --width 200\n  \
stockwise options payoff NIFTY --leg \"buy call 24500\" --leg \"sell call 24800\" --today\n  \
stockwise options TCS                     expected moves (same as `options moves TCS`)"
    )]
    Options {
        #[command(subcommand)]
        action: Option<OptionsCmd>,
        /// Ticker for expected moves (same as `options moves SYMBOL`)
        #[arg(required = true)]
        symbol: Option<String>,
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
    },

    // ── Commodities & bonds ──
    /// Gold and silver: spot in ₹/10 g and USD/oz, COMEX futures, ETFs, SGBs (default: spot)
    #[command(
        alias = "commodities",
        args_conflicts_with_subcommands = true,
        after_help = COMMODITY_HELP
    )]
    Commodity {
        #[command(subcommand)]
        action: Option<CommodityCmd>,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Indian G-secs and T-bills: benchmark yields, outstanding list, price/YTM calculator (default: yields)
    #[command(
        alias = "bond",
        args_conflicts_with_subcommands = true,
        after_help = BONDS_HELP
    )]
    Bonds {
        #[command(subcommand)]
        action: Option<BondsCmd>,
        #[command(flatten)]
        out: TableOutput,
    },

    // ── Strategies & bots ──
    /// Backtest a strategy: one stock, a portfolio, or walk-forward
    Backtest(Box<BacktestArgs>),

    /// SIP / DCA simulator — what if you invested X every month
    Sip {
        symbol: String,
        /// Amount invested each month
        amount: f64,
        #[arg(short, long, default_value = "5y", value_parser = PERIODS)]
        period: String,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// What if you had invested X on a past date
    Whatif {
        symbol: String,
        /// Amount invested
        amount: f64,
        /// Date in YYYY-MM-DD format
        date: String,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Intraday signal scanner: nine strategies over the liquid universe (no sizing, no orders)
    #[command(alias = "bot")]
    Intraday {
        /// Ignored; kept so older scripts still run
        amount: Option<f64>,
        /// Ignored; kept so older scripts still run
        target: Option<f64>,
        /// Add a strategy's entry/exit rule as an extra signal: a built-in, a file in your
        /// strategies folder, file:PATH.toml or wasm:PATH.wasm (as in `backtest -s`)
        #[arg(short, long)]
        strategy: Option<String>,
    },

    /// Long-term picks for a monthly SIP budget
    Longterm {
        /// Monthly SIP budget (default 10000)
        amount: Option<f64>,
        /// India: an NSE index (nifty50 ... smallcap250), `bse` (main board) or `all` (every
        /// BSE stock) instead of the liquid stocks of BSE
        #[arg(long, value_enum, ignore_case = true)]
        universe: Option<market::Universe>,
        /// Print the scores and data provenance as JSON
        #[arg(long)]
        json: bool,
    },

    /// Background worker: intraday paper-trading loop or daily long-term scan
    Daemon {
        #[arg(value_enum, ignore_case = true)]
        mode: DaemonMode,
        /// Paper capital for intraday mode (default 25000)
        amount: Option<f64>,
        /// Intraday: stop after one session instead of waiting for the next
        #[arg(long)]
        once: bool,
    },

    /// Paper-trading simulator — practise without real money
    Sim {
        #[command(subcommand)]
        action: Option<SimCmd>,
    },

    /// AI report via local Ollama: intraday, longterm, portfolio, or a ticker
    Report {
        /// `intraday`, `longterm`, `portfolio`, or a ticker such as RELIANCE
        what: String,
    },

    // ── Portfolio ──
    /// Track holdings, lots and P&L (default: show)
    #[command(alias = "p", args_conflicts_with_subcommands = true)]
    Portfolio {
        /// Currency for totals, a 3-letter code such as INR, USD or EUR (default: the market's)
        #[arg(long, global = true, value_parser = currency_code)]
        base: Option<String>,
        #[command(subcommand)]
        action: Option<PortfolioCmd>,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Manage your watchlist (default: show)
    #[command(alias = "w", args_conflicts_with_subcommands = true)]
    Watch {
        #[command(subcommand)]
        action: Option<WatchCmd>,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Price and technical alerts (default: list)
    #[command(args_conflicts_with_subcommands = true)]
    Alert {
        #[command(subcommand)]
        action: Option<AlertCmd>,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Upcoming results, ex-dividend dates and splits for your holdings and watchlist
    #[command(after_help = CALENDAR_HELP)]
    Calendar {
        /// Symbols to look up (default: portfolio holdings and watchlist)
        symbols: Vec<String>,
        /// How many days ahead to show
        #[arg(long, default_value = "30", value_parser = clap::value_parser!(u32).range(1..=365))]
        days: u32,
        /// Only portfolio holdings (the global --portfolio NAME picks which portfolio)
        #[arg(long, conflicts_with_all = ["watchlist", "symbols"])]
        holdings: bool,
        /// Only the watchlist
        #[arg(long, conflicts_with = "symbols")]
        watchlist: bool,
        #[command(flatten)]
        out: TableOutput,
    },

    /// 12-month dividend, coupon & passive-income calendar, Yield-on-Cost (YoC) and payout safety
    Income {
        #[command(subcommand)]
        action: Option<IncomeAction>,
        /// Number of months to forecast/project (default: 12)
        #[arg(long, default_value = "12", value_parser = clap::value_parser!(u32).range(1..=60))]
        months: u32,
        /// Break down projected income by individual holding
        #[arg(long)]
        by_holding: bool,
        /// Base currency to report income in (default: INR for Indian markets, USD for US)
        #[arg(long)]
        base: Option<String>,
        #[command(flatten)]
        out: TableOutput,
    },

    /// Export portfolio or watchlist to CSV in the current directory
    Export {
        #[arg(value_enum, ignore_case = true)]
        what: ExportWhat,
    },

    /// Import holdings from a broker CSV export or a CAS statement
    Import {
        #[arg(value_enum, ignore_case = true)]
        source: ImportSource,
        /// Path to the exported CSV file (or casparser JSON/CSV for `cas`)
        file: String,
        /// Rebuild holdings from a dated file even if that replaces lots or
        /// sales recorded another way (manual entries, another import)
        #[arg(long)]
        replace: bool,
        /// For an .xlsx workbook with several sheets: the sheet to read
        /// (default: the first whose header fits the importer)
        #[arg(long, value_name = "NAME")]
        sheet: Option<String>,
        /// For `cas` with a .pdf: the statement password (else STOCKWISE_CAS_PASSWORD,
        /// else a hidden prompt). Needs casparser on PATH. Use `-` as FILE to read casparser output from stdin
        #[arg(long, value_name = "PASSWORD")]
        password: Option<String>,
        /// Name the demat account the file belongs to (default: the broker's name), so two
        /// accounts at one broker keep separate lots
        #[arg(long, value_name = "NAME")]
        account: Option<String>,
        /// For `equity-comp`: the stock-plan export's layout (see `equity-comp import --help`)
        #[arg(long, value_enum, ignore_case = true)]
        format: Option<commands::EquityFormat>,
    },

    /// Snapshot portfolio value over time (run daily)
    Wealth,
    /// Net worth: your portfolios plus a ledger of cash, deposits, retirement accounts, gold, property and loans
    #[command(
        args_conflicts_with_subcommands = true,
        after_help = "Examples:\n  \
stockwise networth add ppf \"PPF SBI\" 450000 --rate 7.1\n  \
stockwise networth add fd \"HDFC FD\" 2L --rate 7.25 --maturity 2027-03-31\n  \
stockwise networth add 401k \"Fidelity 401k\" 85000\n  \
stockwise networth add mortgage \"Home loan\" 45L\n  \
stockwise networth                       totals by asset class with your portfolios\n  \
stockwise networth --as-of 2027-03-31    accrue deposits to a date\n  \
stockwise networth list                  every item with its number\n\n\
Liquid net worth counts cash, listed holdings, liquid kinds and matured items,\n\
less every liability. The ledger stays in networth.json in your data folder."
    )]
    Networth {
        #[command(subcommand)]
        action: Option<commands::NetworthCmd>,
        #[command(flatten)]
        report: commands::NetworthReportArgs,
    },
    /// RSU, ESPP and employer stock: vests, cost basis, ESPP dispositions, concentration
    #[command(
        name = "equity-comp",
        args_conflicts_with_subcommands = true,
        after_help = "Examples:\n  \
stockwise equity-comp import BenefitHistory.xlsx --format etrade\n  \
stockwise equity-comp import vests.csv --format generic --account etrade\n  \
stockwise equity-comp grant add GOOGL 400 --start 2025-02-15 --months 48 --every 3 --cliff 12\n  \
stockwise equity-comp employer GOOGL --warn-pct 10 --high-pct 20\n  \
stockwise equity-comp                    grants, vests to come, sales with adjusted basis\n  \
stockwise equity-comp --residence in     India: perquisite and cost in rupees, 24 months\n\n\
Vested net shares become portfolio lots at their FMV on the vest or purchase date. Records\n\
stay in equity_comp.json in your data folder. Estimates, not tax advice."
    )]
    EquityComp {
        #[command(subcommand)]
        action: Option<commands::EquityCompCmd>,
        #[command(flatten)]
        report: commands::EquityReportArgs,
    },
    /// Trades to rebalance your portfolio to targets or equal weight
    Rebalance {
        #[command(flatten)]
        opts: RebalanceOpts,
    },
    /// Tax-loss and LTCG exemption harvesting opportunities
    Harvest {
        /// Short-term capital loss brought forward from earlier years
        #[arg(long, value_name = "AMOUNT")]
        carry_st: Option<f64>,
        /// Long-term capital loss brought forward from earlier years
        #[arg(long, value_name = "AMOUNT")]
        carry_lt: Option<f64>,
        /// US: the lots a loss sale takes (fifo, lifo, hifo, mintax), so only
        /// losses that method reaches are shown [default: config
        /// `lot_method`, else each losing lot by number]. India is FIFO only
        #[arg(long, value_enum, ignore_case = true)]
        lot_method: Option<crate::lot_method::LotMethod>,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Capital-gains tax estimate; `tax export` writes an ITR Schedule CG / Form 8949 / SA108 / Schedule 3 CSV
    #[command(
        args_conflicts_with_subcommands = true,
        subcommand_negates_reqs = true,
        after_help = "Examples:\n  \
stockwise tax in                                  this tax year's estimate\n  \
stockwise tax export in --fy 2025-26 --out cg.csv ITR Schedule CG / 112A CSV\n  \
stockwise tax export us --fy 2025 --json          Form 8949 rows as JSON\n  \
stockwise tax uk                                  Section 104 holdings, same-day and 30-day rules\n  \
stockwise tax export uk --fy 2024-25              SA108 worksheet CSV\n  \
stockwise tax export ca --fy 2025 --json          Schedule 3 with ACB and superficial losses\n  \
stockwise tax advance                             advance tax quarterly instalments (in)\n  \
stockwise tax advance --fy 2025-26 --paid 25000   track shortfall and 234C interest\n  \
stockwise tax reconcile taxpnl.xlsx               compare with Zerodha/Groww/Upstox tax P&L\n  \
stockwise tax income --fy 2026-27                 dividends and interest with TDS (Schedule OS)\n  \
stockwise tax foreign --year 2025                 Schedule FA and Form 67 (foreign assets)\n  \
stockwise tax export in --audit-pack audit/       one workpaper CSV per sale\n\n\
Estimates: verify with your CA or your broker's tax statements before filing."
    )]
    Tax {
        #[command(subcommand)]
        action: Option<TaxCmd>,
        #[arg(value_enum, ignore_case = true, required = true)]
        country: Option<TaxCountry>,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Dividend calendar for portfolio + watchlist
    Divcal,
    /// Correlation between your holdings — find redundant positions
    Pcorr,

    // ── Planning ──
    /// Goal planner: horizon-aware, post-tax SIP, retirement, education, SWP, emergency fund and loan prepayment
    #[command(after_help = "Examples:\n  \
stockwise goal sip --target 1cr --years 15 --step-up 10\n  \
stockwise goal sip --target 10L --months 9 --json\n  \
stockwise goal sip --target 50L --by 2031-06 --inflation 6 --from-portfolio\n  \
stockwise goal retire --monthly-expense 80000 --years-to-retire 20 --years-in-retirement 30\n  \
stockwise goal education --cost 25L --years 10 --json\n  \
stockwise goal add house --target 50L --by 2031-06 --holdings NIFTYBEES\n  \
stockwise goal list\n  \
stockwise goal swp --corpus 1cr --withdrawal 50000\n  \
stockwise goal emergency --monthly-expense 60000\n  \
stockwise goal prepay --principal 50L --loan-rate 9 --remaining-months 240 --extra 10000\n\n\
Without --return the return follows the horizon: capital preservation up to\n\
24 months, conservative hybrid to 60, long-term growth beyond. Taxes and exit\n\
loads are estimates. Amounts take Indian units: 50k, 25L (lakh), 1cr (crore).")]
    Goal {
        #[command(subcommand)]
        action: Option<GoalCmd>,
    },

    // ── Live trading ──
    /// Live orders: Angel One; Zerodha/Upstox/Dhan/Fyers experimental (real money — try `sim` first)
    Trade {
        /// Broker to use. angel is the original integration; zerodha, upstox, dhan and
        /// fyers are experimental — untested against a live account
        #[arg(
            long,
            global = true,
            value_enum,
            env = "STOCKWISE_BROKER",
            default_value = "angel",
            ignore_case = true
        )]
        broker: brokers::BrokerKind,
        #[command(subcommand)]
        action: TradeCmd,
    },

    // ── AI assistants ──
    /// Connect StockWise to AI apps and coding agents (Claude, ChatGPT Codex, Gemini,
    /// Antigravity, Cursor, VS Code, ...): adds the MCP server and the skill
    #[command(after_help = "Examples:\n  \
stockwise connect                      # every app found on this computer\n  \
stockwise connect antigravity cursor   # just these\n  \
stockwise connect --all --allow-writes # watchlist, alerts, goals, notes, profile too\n  \
stockwise connect --list\n  \
stockwise connect cursor --remove\n\n\
Each config file is backed up (<file>.stockwise.bak) and only the stockwise entry changes. \
Restart the app afterwards. Goose and Continue get the lines to paste.")]
    Connect {
        /// Apps to connect (default: those found on this computer)
        #[arg(value_parser = clap::builder::PossibleValuesParser::new(connect::IDS))]
        clients: Vec<String>,
        /// Every app StockWise knows, found or not
        #[arg(long, conflicts_with = "clients")]
        all: bool,
        /// Show the apps, whether each is found, and where its config lives
        #[arg(long)]
        list: bool,
        /// Take StockWise out of the apps instead
        #[arg(long)]
        remove: bool,
        /// Let the assistant change the watchlist, alerts, goals, targets, notes and profile
        /// (each change is undoable with `stockwise undo`)
        #[arg(long)]
        allow_writes: bool,
        /// Also let it record portfolio lots (implies --allow-writes)
        #[arg(long)]
        allow_portfolio: bool,
        /// Do not install the agent skill (Claude Code, Antigravity)
        #[arg(long)]
        no_skill: bool,
        /// Show what would change without writing anything
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Undo a change an assistant made to the watchlist, alerts, goals, targets, profile,
    /// notes or portfolio (`stockwise mcp --allow-writes`, `ask --auto`)
    Undo {
        /// The change to undo (default: the newest one not yet undone)
        id: Option<u64>,
        /// List the recorded changes instead
        #[arg(long)]
        list: bool,
        /// Undo even if a file was edited after the change (that edit is lost)
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Ask in plain English; the AI model answers with StockWise's tools, knowing your profile
    #[command(after_help = "Examples:\n  \
stockwise ask \"how is my portfolio doing?\"\n  \
stockwise ask \"compare TCS and INFY on RSI and 1-year risk\" --verbose\n  \
stockwise ask -c \"and INFY's dividends?\"        # carry on the last conversation\n  \
stockwise ask -i                                 # a conversation in the terminal\n  \
stockwise ask --playbook checkup                 # portfolio checkup\n  \
stockwise ask --auto \"add TCS to my watchlist\"   # let it change your workspace\n  \
stockwise ask --sessions\n\n\
Uses STOCKWISE_AI_PROVIDER (local Ollama by default) and needs a model with tool calling. \
The tools read data; with --auto they may also change your watchlist, alerts, goals, targets, \
notes and profile (undo with `stockwise undo`). Nothing is ever ordered. Not financial advice.")]
    Ask {
        /// The question (quote it, or give it as several words)
        #[arg(num_args = 0..)]
        question: Vec<String>,
        /// A conversation: keep asking until you type exit (or press Ctrl-D)
        #[arg(short, long)]
        interactive: bool,
        /// Carry on the most recent conversation
        #[arg(short = 'c', long = "continue", conflicts_with = "resume")]
        continue_last: bool,
        /// Carry on conversation ID (see --sessions)
        #[arg(long, value_name = "ID")]
        resume: Option<i64>,
        /// List saved conversations
        #[arg(long, conflicts_with_all = ["question", "interactive", "continue_last", "resume", "playbook"])]
        sessions: bool,
        /// A prepared task: checkup (portfolio), tax-season, earnings
        #[arg(long, value_enum)]
        playbook: Option<ask::Playbook>,
        /// Let the model change your watchlist, alerts, goals, targets, notes and profile
        /// (each change is undoable with `stockwise undo`)
        #[arg(long)]
        auto: bool,
        /// Most model requests; the last one must answer without tools
        #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u32).range(1..=20))]
        max_steps: u32,
        /// Token budget across all requests (input + output); past it the model must answer
        #[arg(long, default_value_t = 100_000, value_parser = clap::value_parser!(u64).range(1_000..=2_000_000))]
        max_tokens: u64,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// MCP server for AI assistants (Claude, Codex, Gemini, Antigravity, Cursor) over stdio or HTTP
    #[command(after_help = "Examples:\n  \
stockwise mcp                          stdio, for Claude, Codex, Gemini, Antigravity, Cursor, ...\n  \
stockwise mcp --allow-writes           also change the watchlist, alerts, goals, notes, profile\n  \
stockwise mcp --http 127.0.0.1:8788    Streamable HTTP at http://127.0.0.1:8788/mcp\n  \
stockwise mcp --list-tools             the tools and their input schemas as JSON\n\n\
Add it to your AI apps: stockwise connect\n\
Tools read unless --allow-writes or --allow-portfolio is given; each change is undoable with \
`stockwise undo`. Live orders are never exposed: --allow-orders only adds a dry-run preview \
that returns the `stockwise trade` command for you to run yourself.")]
    Mcp {
        /// Serve Streamable HTTP at http://ADDR/mcp instead of stdio, e.g. 127.0.0.1:8788
        #[arg(long, value_name = "ADDR")]
        http: Option<String>,
        /// Allow a non-loopback --http address; requires a STOCKWISE_API_TOKEN bearer token
        #[arg(long, requires = "http")]
        allow_remote: bool,
        /// Add an order_preview tool (dry-run previews only; it never places an order)
        #[arg(long)]
        allow_orders: bool,
        /// Add tools that change the workspace: watchlist, alerts, goals, target weights,
        /// the investor profile and notes. Every change can be undone with `stockwise undo`
        #[arg(long)]
        allow_writes: bool,
        /// Also add tools that record purchases and sales in the portfolio (implies
        /// --allow-writes; undoable; they never place orders)
        #[arg(long)]
        allow_portfolio: bool,
        /// Print the tools and their input schemas as JSON and exit
        #[arg(long)]
        list_tools: bool,
    },

    // ── Interfaces ──
    /// Full-screen live dashboard: indices, watchlist, portfolio, alerts, charts
    Tui {
        /// Seconds between price refreshes (quotes are cached for 30s)
        #[arg(
            short,
            long,
            default_value_t = 30,
            value_parser = clap::value_parser!(u64).range(10..=3600)
        )]
        interval: u64,
        /// Print one frame of COLSxROWS to stdout and exit (for screenshots)
        #[arg(long, value_name = "COLSxROWS", hide = true)]
        snapshot: Option<String>,
    },

    /// Read-only web dashboard, JSON API and Prometheus metrics over HTTP
    Serve {
        /// Address to listen on. Non-loopback needs --allow-remote
        #[arg(long, default_value = "127.0.0.1:8787", env = "STOCKWISE_BIND")]
        bind: String,
        /// Allow a non-loopback --bind; requires a STOCKWISE_API_TOKEN bearer token
        #[arg(long)]
        allow_remote: bool,
        /// Open the dashboard in your browser once the server is listening
        #[arg(long)]
        open: bool,
    },

    /// One-line portfolio day change and quotes for tmux, waybar, sketchybar, starship
    #[command(after_help = STATUSBAR_HELP)]
    Statusbar {
        /// Output dialect
        #[arg(long, value_enum, default_value = "tmux", ignore_case = true)]
        format: commands::StatusbarFormat,
        /// Show these symbols instead of the portfolio, e.g. RELIANCE,TCS
        #[arg(long, value_delimiter = ',', value_name = "A,B")]
        symbols: Vec<String>,
        /// At most this many symbols after the portfolio change
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(0..=20))]
        max: u64,
        /// Go to the network at most once per SECS (the line is cached in between)
        #[arg(
            long,
            default_value_t = 60,
            value_name = "SECS",
            value_parser = clap::value_parser!(u64).range(5..=86400)
        )]
        refresh: u64,
        /// Show the portfolio's day change in percent only, never an amount
        /// (for a screen others can see)
        #[arg(long, visible_alias = "privacy")]
        pct_only: bool,
    },

    // ── Setup ──
    /// Encrypted, portable backup of your data: export to a .swbak file, restore from one
    #[command(after_help = "Examples:\n  \
stockwise backup export ~/Dropbox/stockwise.swbak\n  \
stockwise backup restore ~/Dropbox/stockwise.swbak --dry-run\n\n\
The passphrase is asked for (hidden), or read from --passphrase-fd N or \
STOCKWISE_BACKUP_PASSPHRASE. Broker tokens, caches and notification secrets are never included.")]
    Backup {
        #[command(subcommand)]
        action: BackupCmd,
    },

    /// Family continuity: where each account is, nominees, red flags and a printable dossier
    #[command(after_help = "Examples:\n  \
stockwise continuity add zerodha --institution Zerodha --account-id 1208160012345678 \
--jurisdiction IN --wrapper demat --nominee yes --link-portfolio default\n  \
stockwise continuity household --executor \"Asha Rao, +91 98200 00000\"\n  \
stockwise continuity check\n  \
stockwise continuity export --output dossier.html --redact-amounts\n\n\
Only the last 4 digits of an account id are kept. Text that looks like a password, key or \
token is refused. Works offline from local files.")]
    Continuity {
        #[command(subcommand)]
        action: ContinuityCmd,
    },

    /// Investor profile mode (passive, active, ultra) and personal guardrails
    Profile(Box<ProfileArgs>),

    /// Your defaults: config file path, effective settings, template (default: show)
    Config {
        #[command(subcommand)]
        action: Option<ConfigCmd>,
    },

    /// Notification channels for alerts and the daemon (default: status)
    Notify {
        #[command(subcommand)]
        action: Option<NotifyCmd>,
    },

    /// Automatic monitoring of every holding: big drops, 52-week lows, gaps, dates tomorrow, ...
    Monitor {
        #[command(subcommand)]
        action: Option<MonitorCmd>,
    },

    /// The after-close digest: day P&L, contributors with reasons, alerts, dates coming up
    Digest {
        /// Send it to the notification channels too
        #[arg(long)]
        send: bool,
        #[command(flatten)]
        out: JsonOutput,
    },

    /// Two-way Telegram bot: /hot, /today, /review, /digest, plus scheduled digests
    Telegram {
        /// Answer pending messages once and exit
        #[arg(long)]
        once: bool,
    },

    /// Check for a new release and update this binary (or print the package manager's command)
    #[command(
        alias = "self-update",
        after_help = "Examples:\n  \
stockwise update --check   # show the installed and latest version and the install channel\n  \
stockwise update           # install the latest release (install.sh or archive installs)\n\n\
Installs from Homebrew, Scoop, winget, Nix, Cargo, npm, pipx, uv, .deb/.rpm or Docker are \
never changed: the command prints that package manager's upgrade command instead. \
The download is verified against its SHA-256 checksum before the binary is replaced."
    )]
    Update {
        /// Only report the installed version, the latest release and the install channel
        #[arg(long)]
        check: bool,
    },

    /// Report a bug or suggest an idea: opens a GitHub issue form with your version and OS filled in
    #[command(after_help = "Examples:\n  \
stockwise feedback            # bug report form\n  \
stockwise feedback idea       # feature request form\n  \
stockwise feedback --print    # print the link instead of opening a browser\n\n\
Only the StockWise version, OS/architecture and install method go in the link \
(never symbols, portfolio data or settings). Nothing is sent until you submit the \
form in your browser.")]
    Feedback {
        /// Which form to open
        #[arg(value_enum, default_value_t = commands::FeedbackKind::Bug)]
        kind: commands::FeedbackKind,
        /// Print the link instead of opening a browser
        #[arg(long)]
        print: bool,
    },

    /// Print a shell completion script (bash, zsh, fish, powershell, elvish)
    Completions {
        #[arg(value_enum, ignore_case = true)]
        shell: clap_complete::Shell,
    },
    /// Print the man page, or write one page per command with --dir
    #[command(after_help = "Examples:\n  \
stockwise man > stockwise.1 && man ./stockwise.1\n  \
stockwise man --dir ~/.local/share/man/man1    then: man stockwise-backtest")]
    Man {
        /// Write stockwise.1 and a stockwise-<command>.1 page per command into DIR
        #[arg(long, value_name = "DIR")]
        dir: Option<std::path::PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum CapArg {
    Mega,
    Large,
    Mid,
    Small,
    Micro,
}

impl From<CapArg> for db::CapTier {
    fn from(c: CapArg) -> Self {
        match c {
            CapArg::Mega => Self::Mega,
            CapArg::Large => Self::Large,
            CapArg::Mid => Self::Mid,
            CapArg::Small => Self::Small,
            CapArg::Micro => Self::Micro,
        }
    }
}

#[derive(Subcommand)]
enum WorkerAction {
    /// Start the background worker (quotes while open, tasks, alerts, post-close sync)
    Start,
    /// Stop it
    Stop,
    /// Is it running, and what is queued
    Status,
    /// Run it in this terminal (what `start` launches)
    Run {
        /// One pass and exit (for cron): alerts, the holding monitor, held
        /// notices, and the post-close digest when it is due
        #[arg(long)]
        once: bool,
    },
    /// Start it at login as a user launchd agent (macOS) or systemd user service (Linux)
    #[command(after_help = "Examples:\n  \
stockwise worker install --dry-run       show the unit file and commands, change nothing\n  \
stockwise -m us worker install           the worker for the US market\n\n\
Writes ~/Library/LaunchAgents/com.stockwise.worker.plist or\n\
~/.config/systemd/user/stockwise-worker.service (never a system-wide location),\n\
running this executable with `worker run`. STOCKWISE_HOME, STOCKWISE_CONFIG and\n\
STOCKWISE_PORTFOLIO are carried over when set.")]
    Install {
        /// Print the unit file and the commands without writing or running anything
        #[arg(long)]
        dry_run: bool,
        /// Minutes to wait before restarting a worker that exited with an error
        #[arg(long, default_value_t = 1, value_name = "MIN", value_parser = clap::value_parser!(u64).range(1..=1440))]
        interval: u64,
    },
    /// Stop the login service and remove its unit file
    Uninstall {
        /// Print what would be run and removed, and do nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Is the login service installed and loaded
    ServiceStatus,
}

#[derive(Subcommand)]
enum TasksAction {
    /// List recent tasks (the default)
    List {
        /// How many tasks to show, newest first
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Show one task with its result
    Show {
        /// Task id, from `stockwise tasks list`
        id: i64,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running task
    Cancel {
        /// Task id, from `stockwise tasks list`
        id: i64,
    },
    /// Queue a task for the worker
    Add {
        /// What the worker should do
        #[arg(value_enum, ignore_case = true)]
        kind: worker::TaskKind,
        /// For `run`: the stockwise command, after `--`
        #[arg(last = true)]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum CacheAction {
    /// Show entries, size and location of `cache.db`
    Status,
    /// Fill `market_snapshots` with the market universe and your holdings
    Warm {
        /// Queue it as a task for the worker instead of running now
        #[arg(long)]
        background: bool,
    },
    /// Filter cached market snapshots with SQL, offline (cap, sector, P/E, ...)
    Snapshots {
        /// Market-cap bucket
        #[arg(long, value_enum, ignore_case = true)]
        cap: Option<CapArg>,
        /// Only this sector, as stored (e.g. "Technology")
        #[arg(long)]
        sector: Option<String>,
        /// Minimum trailing P/E
        #[arg(long)]
        min_pe: Option<f64>,
        /// Maximum trailing P/E
        #[arg(long)]
        max_pe: Option<f64>,
        /// Minimum return on equity, percent
        #[arg(long)]
        min_roe: Option<f64>,
        /// Minimum dividend yield, percent
        #[arg(long)]
        min_div_yield: Option<f64>,
        /// Minimum relative volume (today vs 3-month average)
        #[arg(long)]
        min_rvol: Option<f64>,
        /// Sort by: symbol, mcap, price, change_1d, rvol, pe, roe, div_yield
        #[arg(long, default_value = "mcap")]
        sort: String,
        /// Smallest first
        #[arg(long)]
        asc: bool,
        /// How many rows to show
        #[arg(long, default_value_t = 25)]
        limit: usize,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
    /// Delete cached data: http (default), quotes, snapshots, bars, results,
    /// members or all (your portfolio and settings are untouched)
    Clear {
        #[arg(value_enum, ignore_case = true, default_value = "http")]
        what: db::CacheTarget,
    },
}

#[derive(Subcommand)]
enum PortfolioCmd {
    /// Export lots, sales and dividends as a beancount or hledger journal
    Export {
        #[arg(long, value_enum, ignore_case = true)]
        format: JournalFormat,
        /// Write to this file instead of standard output
        #[arg(short, long, value_name = "FILE")]
        output: Option<std::path::PathBuf>,
    },
    /// Add a purchase as a new lot
    Add {
        symbol: String,
        /// Number of shares
        shares: f64,
        /// Price paid per share
        cost: f64,
        /// Purchase date, YYYY-MM-DD (default: today) — used for LTCG/STCG and XIRR
        #[arg(long)]
        date: Option<String>,
        /// Save even if Yahoo Finance does not know the ticker
        #[arg(long)]
        force: bool,
        /// Currency the price was paid in (e.g. INR for a US share bought with rupees);
        /// converted at that day's exchange rate. The market comes from -m/--market
        #[arg(long, value_parser = currency_code)]
        currency: Option<String>,
        /// Brokerage, taxes and fees paid on the purchase, in total (in the
        /// --currency paid, else the holding's); counted in realized P&L.
        /// `auto` estimates an NSE/BSE delivery buy's STT, stamp duty,
        /// exchange, SEBI and GST charges (no brokerage)
        #[arg(long, value_parser = trade_charges::parse)]
        charges: Option<trade_charges::ChargesArg>,
    },
    /// Record a sale: oldest lots first (FIFO), realized P&L kept for `tax`
    Sell {
        symbol: String,
        /// Number of shares sold
        shares: f64,
        /// Sale price per share (default: the live price; required with a past --date)
        price: Option<f64>,
        /// Sale date, YYYY-MM-DD (default: today)
        #[arg(long)]
        date: Option<String>,
        /// Show the lots, tax and LTCG countdown without recording the sale
        #[arg(long, alias = "dry-run")]
        preview: bool,
        /// Sell from these lots, in this order (numbers from `portfolio lots`;
        /// e.g. 3,1): specific identification for US/UK shares. Indian shares
        /// and funds always sell oldest first
        #[arg(long, value_delimiter = ',', value_name = "N,N")]
        lots: Vec<usize>,
        /// Which lots the sale takes where tax follows the lot (US shares):
        /// fifo, lifo, hifo or mintax [default: config `lot_method`, else
        /// fifo]. Indian shares are first-in, first-out by law; UK and
        /// Canadian shares are pooled
        #[arg(long, value_enum, ignore_case = true, conflicts_with = "lots")]
        lot_method: Option<crate::lot_method::LotMethod>,
        /// Brokerage, taxes and fees paid on the sale, in total; realized P&L is net of them.
        /// `auto` estimates an NSE/BSE delivery sell's STT, exchange, SEBI,
        /// GST and DP charges (no brokerage). Not with --preview, whose
        /// figures are before charges
        #[arg(long, value_parser = trade_charges::parse, conflicts_with = "preview")]
        charges: Option<trade_charges::ChargesArg>,
    },
    /// A holding's lots, sales and dividends; --lot N fixes or deletes a lot, --undo-sale N puts a sale back
    #[command(group(clap::ArgGroup::new("lot_change").multiple(true)))]
    Lots {
        symbol: String,
        /// Lot number (from the list) to change with --date, --qty, --price or --delete
        #[arg(long, requires = "lot_change")]
        lot: Option<usize>,
        /// Correct purchase date for --lot, YYYY-MM-DD
        #[arg(long, requires = "lot", group = "lot_change")]
        date: Option<String>,
        /// Correct quantity for --lot
        #[arg(long, requires = "lot", group = "lot_change")]
        qty: Option<f64>,
        /// Correct price per share for --lot
        #[arg(long, requires = "lot", group = "lot_change")]
        price: Option<f64>,
        /// Delete --lot without recording a sale
        #[arg(
            long,
            requires = "lot",
            group = "lot_change",
            conflicts_with_all = ["date", "qty", "price"]
        )]
        delete: bool,
        /// Undo sale N (from the list): drop it from realised gains and put the shares back as their lot
        #[arg(long, value_name = "N", conflicts_with = "lot")]
        undo_sale: Option<usize>,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Splits, reverse splits, bonuses, demergers/spin-offs, merger fractions, rights issues and
    /// dividends since you bought; --apply records them (journalled, --undo takes them back)
    Actions {
        /// Only this holding (default: all)
        symbol: Option<String>,
        /// Adjust lots and record dividends (otherwise only shows them)
        #[arg(long, conflicts_with_all = ["undo", "journal"])]
        apply: bool,
        /// Take back the newest journalled change (actions --apply, demerger, rename,
        /// return-of-capital, sync --apply)
        #[arg(long, conflicts_with_all = ["symbol", "journal"])]
        undo: bool,
        /// List the journalled changes
        #[arg(long, conflicts_with = "symbol")]
        journal: bool,
    },
    /// Record a demerger or spin-off: PARENT lots keep their dates and part of their cost,
    /// new CHILD lots get the rest with the same purchase dates
    #[command(alias = "spinoff")]
    Demerger {
        parent: String,
        child: String,
        /// A:B — A new CHILD shares for every B PARENT shares held (default: the built-in table)
        #[arg(long, value_name = "A:B")]
        ratio: Option<String>,
        /// Percent of PARENT's cost that moves to CHILD (India: the company's cost
        /// apportionment notice; US: Form 8937)
        #[arg(long, value_name = "PCT")]
        cost_split: Option<f64>,
        /// Record date: lots bought before it are entitled (default: every lot held now)
        #[arg(long, value_name = "YYYY-MM-DD")]
        date: Option<String>,
    },
    /// Rename a holding (a new ticker for the same company), keeping lots, sales and dividends
    Rename { old: String, new: String },
    /// Record a return of capital: cuts the cost of the lots held on the ex-date
    #[command(alias = "roc")]
    ReturnOfCapital {
        symbol: String,
        /// Amount returned per share
        per_share: f64,
        /// Ex-date, YYYY-MM-DD
        #[arg(long, value_name = "YYYY-MM-DD")]
        date: String,
    },
    /// Compare your lots with a broker's holdings (read-only) and report the drift with
    /// suggested fixes; --apply adds missing buys. Without BROKER: the last daily report
    Sync {
        #[arg(value_enum, ignore_case = true)]
        broker: Option<brokers::BrokerKind>,
        /// Add the missing buys as lots (estimated dates); nothing else is written
        #[arg(long, requires = "broker")]
        apply: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Remove a holding and its lots without recording a sale
    #[command(alias = "rm")]
    Remove {
        symbol: String,
        /// Don't ask, even when the holding has more than one lot
        #[arg(short, long)]
        yes: bool,
    },
    /// List the last 5 saved versions of the portfolio, or bring version N back
    Restore {
        /// Backup to restore (1 = the version before the last change)
        n: Option<usize>,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Show holdings with live P&L and XIRR
    Show {
        #[command(flatten)]
        out: TableOutput,
    },
    /// List your portfolios (see --portfolio)
    List,
    /// Time-weighted return vs NIFTY 50 / S&P 500: alpha, beta, attribution by holding and sector
    Benchmark {
        /// NIFTY, SENSEX, BANKNIFTY, NIFTY500, SP500, NASDAQ, NASDAQ100, DOW, an index such as
        /// ^NSEI, or a ticker [default: NIFTY; SP500 with -m us]
        benchmark: Option<String>,
        #[arg(short, long, default_value = "1y", value_parser = BENCHMARK_PERIODS)]
        period: String,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Public Market Equivalent (Index Twin): mirror exact cash flows into a benchmark index
    Pme {
        /// Benchmark index or ETF [default: NIFTY for India, SP500 for US]
        benchmark: Option<String>,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Target allocation weights and drift tolerance for rebalancing
    Target {
        #[command(subcommand)]
        action: Option<TargetCmd>,
    },
    /// Trades to rebalance your portfolio to targets or equal weight
    Rebalance {
        #[command(flatten)]
        opts: RebalanceOpts,
    },
    /// Dashboard: holdings by market, currency, cap tier and sector, tax terms, risk and
    /// observations (readings, not recommendations)
    #[command(alias = "dash")]
    Analyze {
        /// Skip the year of prices and sector lookups (no risk figures; faster)
        #[arg(long)]
        quick: bool,
        /// With --csv: the market, currency, cap-tier and sector tables instead of the holdings
        #[arg(long, requires = "csv")]
        groups: bool,
        /// `--csv` prints the holdings table (or, with --groups, the breakdowns); `--json` everything
        #[command(flatten)]
        out: TableOutput,
    },
    /// Rule-based action for every holding, sorted EXIT, TRIM, ADD, HOLD, with reasons,
    /// invalidation level, review date, size and tax notes
    Review {
        /// long (years) or short (weeks to months)
        #[arg(long, value_enum, ignore_case = true, default_value = "long")]
        horizon: picks::Horizon,
        /// `--json` prints every holding with its `action`, `--csv` one row per holding
        #[command(flatten)]
        out: TableOutput,
    },
    /// Scan for readings worth a look in six lenses (concentration, forensic flags, valuation,
    /// downside, fees and tax, goals), ranked by the money at stake. Observations, not advice
    Checkup {
        /// Use only local data and the cache (no statements, fund costs or live prices)
        #[arg(long)]
        offline: bool,
        /// `--json` prints the whole report, `--csv` one row per finding
        #[command(flatten)]
        out: TableOutput,
    },
    /// Year in review: return vs benchmark, winners and laggards, cash flows, diversification
    /// and tax readiness. Default: the current Indian FY for a rupee portfolio, else the
    /// current calendar year
    Wrap {
        /// Calendar year, e.g. 2026
        #[arg(long, value_name = "YYYY", conflicts_with = "fy")]
        year: Option<String>,
        /// Indian financial year (April to March), e.g. 2026-27
        #[arg(long, value_name = "YYYY-YY")]
        fy: Option<String>,
        /// Replace amounts with percentages and shares, for a card safe to share
        #[arg(long)]
        redact: bool,
        /// Use only local data and the cache
        #[arg(long)]
        offline: bool,
        /// Print the card as JSON
        #[arg(long)]
        json: bool,
    },
    /// Portfolio X-Ray: look-through overlap, market-cap and sector concentration
    #[command(alias = "x-ray")]
    Xray {
        /// Print X-Ray report as JSON
        #[arg(long)]
        json: bool,
    },
    /// 12-month dividend, coupon & passive-income calendar and Yield-on-Cost (YoC)
    Income {
        /// Number of months to forecast/project (default: 12)
        #[arg(long, default_value = "12", value_parser = clap::value_parser!(u32).range(1..=60))]
        months: u32,
        /// Break down projected income by individual holding
        #[arg(long)]
        by_holding: bool,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Alias for `portfolio income`
    Dividends {
        /// Number of months to forecast/project (default: 12)
        #[arg(long, default_value = "12", value_parser = clap::value_parser!(u32).range(1..=60))]
        months: u32,
        /// Break down projected income by individual holding
        #[arg(long)]
        by_holding: bool,
        #[command(flatten)]
        out: TableOutput,
    },
}

/// `rebalance` options (top level and under `portfolio`).
#[derive(clap::Args, Debug)]
struct RebalanceOpts {
    /// New cash to invest: buy-only, never sells (add --with-sells for a full rebalance)
    #[arg(long, conflicts_with = "raise")]
    inflow: Option<f64>,
    /// With --inflow: also sell overweight holdings (full rebalance on the larger total)
    #[arg(long, requires = "inflow")]
    with_sells: bool,
    /// Sell only, to raise this much cash (after costs) at the lowest tax
    #[arg(long, value_name = "AMOUNT")]
    raise: Option<f64>,
    /// Cash to keep uninvested (taken from the new cash, or raised as well)
    #[arg(long, value_name = "AMOUNT")]
    cash_buffer: Option<f64>,
    /// Drift tolerance band percentage (e.g. 2.0 for +/-2%)
    #[arg(long)]
    drift: Option<f64>,
    /// Skip orders worth less than this [default: ₹1,000 / $20]
    #[arg(long, value_name = "AMOUNT")]
    min_trade: Option<f64>,
    /// Brokerage per share order, in the base currency [default: 0]
    #[arg(long, value_name = "AMOUNT")]
    brokerage: Option<f64>,
    /// FX spread on trades in another currency, in percent [default: 0.5]
    #[arg(long, value_name = "PCT")]
    fx_spread: Option<f64>,
    /// One-off target weights (e.g. TCS:25 RELIANCE:35 or TCS=25,INFY=25)
    #[arg(num_args = 0..)]
    targets: Vec<String>,
    /// Print rebalance plan as JSON
    #[arg(long)]
    json: bool,
}

impl RebalanceOpts {
    fn into_args(self) -> anyhow::Result<(commands::RebalanceArgs, bool)> {
        for (name, v) in [
            ("--inflow", self.inflow),
            ("--raise", self.raise),
            ("--cash-buffer", self.cash_buffer),
            ("--min-trade", self.min_trade),
            ("--brokerage", self.brokerage),
            ("--fx-spread", self.fx_spread),
        ] {
            if let Some(x) = v
                && !(x >= 0.0 && x.is_finite())
            {
                anyhow::bail!("{name} must be a positive amount, got {x}");
            }
        }
        Ok((
            commands::RebalanceArgs {
                targets: crate::rebalance::parse_targets(&self.targets)?,
                inflow: self.inflow,
                with_sells: self.with_sells,
                raise: self.raise,
                cash_buffer: self.cash_buffer,
                drift: self.drift,
                min_trade: self.min_trade,
                brokerage: self.brokerage,
                fx_spread: self.fx_spread,
            },
            self.json,
        ))
    }
}

#[derive(Subcommand)]
enum TargetCmd {
    /// Set a target weight for a symbol or sector
    Set {
        /// Symbol (e.g. TCS) or sector (e.g. Technology)
        key: String,
        /// Target weight percentage (0 to 100)
        percentage: f64,
    },
    /// Show current target allocations and drift tolerance
    Show {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Remove a target weight
    #[command(alias = "rm")]
    Remove {
        /// Symbol or sector to remove
        key: String,
    },
    /// Clear all target weights
    Clear,
    /// Where each target stands against its 5/25 band; with PERCENT, set the
    /// default drift tolerance instead (e.g. 2.0 for +/-2%)
    Drift {
        /// Drift tolerance percentage to save
        percentage: Option<f64>,
        /// Output the report as JSON
        #[arg(long)]
        json: bool,
    },
}

/// Periods `portfolio benchmark` accepts: long enough for daily returns.
const BENCHMARK_PERIODS: [&str; 9] = ["1mo", "3mo", "6mo", "ytd", "1y", "2y", "5y", "10y", "max"];

#[derive(Subcommand)]
enum TaxCmd {
    /// Capital-gains schedule of a tax year's sales: ITR Schedule CG / 112A (in), Form 8949 (us), SA108 (uk) or Schedule 3 (ca)
    #[command(
        after_help = "An estimate from the sales StockWise recorded (`portfolio sell`, \
tradebook and CAS imports) — verify it with your broker's tax P&L before filing."
    )]
    Export {
        /// `in` (ITR Schedule CG / 112A), `us` (Form 8949), `uk` (SA108) or
        /// `ca` (Schedule 3) [default: in; us with -m us]
        #[arg(value_enum, ignore_case = true)]
        country: Option<ExportCountry>,
        /// Tax year: 2025-26 or AY2026-27 for India, 2025-26 for the UK, 2025
        /// for the US and Canada [default: the current one]
        #[arg(long, value_name = "YEAR")]
        fy: Option<String>,
        /// Write the file here and print a summary, instead of printing it
        #[arg(long, value_name = "FILE")]
        out: Option<std::path::PathBuf>,
        /// JSON instead of CSV
        #[arg(long)]
        json: bool,
        /// India: which schedule — cg (capital gains, the default), os
        /// (dividends and interest), fa (foreign assets, calendar year) or
        /// form67 (foreign tax credit)
        #[arg(long, value_enum, default_value = "cg")]
        schedule: commands::ExportSchedule,
        /// India: write one workpaper CSV per sale (lot, dates, cost, 31 Jan
        /// 2018 FMV, gain, rule applied), summary.csv and the Schedule CG
        /// CSV into this directory
        #[arg(long, value_name = "DIR", conflicts_with_all = ["out", "json"])]
        audit_pack: Option<std::path::PathBuf>,
        /// Your slab rate in percent, for the Form 67 credit limit
        #[arg(long, value_name = "PCT", default_value_t = 30.0)]
        slab: f64,
        /// Rate of tax withheld abroad on foreign dividends, in percent
        /// (`--schedule os|form67`) [default: unknown]
        #[arg(long, value_name = "PCT")]
        withholding: Option<f64>,
    },
    /// Compare realised gains with a broker's tax P&L (Zerodha, Groww, Upstox; CSV or .xlsx)
    #[command(
        after_help = "Matches sale by sale on ISIN (or symbol) and sale date, and \
explains each difference: buy date or cost, grandfathering, charges, quantity. Read-only.\n\n\
Examples:\n  \
stockwise tax reconcile ~/Downloads/taxpnl-FY2026-27.xlsx\n  \
stockwise tax reconcile groww-capital-gains.csv --fy 2026-27 --json"
    )]
    Reconcile {
        /// The broker's tax P&L / capital-gains report
        file: std::path::PathBuf,
        /// Whose file it is [default: detected from the file]
        #[arg(long, value_enum, ignore_case = true)]
        broker: Option<crate::tax_reconcile::Broker>,
        /// Financial year: 2025-26 or AY2026-27 [default: the year of the file's sales]
        #[arg(long, value_name = "YEAR")]
        fy: Option<String>,
        /// Compare every StockWise sale, not just those from this broker's
        /// account (sales saved without an account are always compared)
        #[arg(long)]
        all_accounts: bool,
        #[command(flatten)]
        format: TableOutput,
    },
    /// Dividend and interest income with TDS by advance-tax quarter (ITR Schedule OS)
    Income {
        /// Financial year: 2025-26 or AY2026-27 [default: current FY]
        #[arg(long, value_name = "YEAR")]
        fy: Option<String>,
        /// Also write the Schedule OS CSV to this file
        #[arg(long, value_name = "FILE")]
        out: Option<std::path::PathBuf>,
        /// Rate of tax withheld abroad on foreign dividends, in percent, as
        /// your broker's statement shows it (US: 25 with a W-8BEN, else 30)
        #[arg(long, value_name = "PCT")]
        withholding: Option<f64>,
        #[command(flatten)]
        format: TableOutput,
    },
    /// Foreign assets (Schedule FA, calendar year) and foreign tax credit (Form 67)
    Foreign {
        /// Financial year; Schedule FA covers the calendar year it starts in
        #[arg(long, value_name = "YEAR", conflicts_with = "year")]
        fy: Option<String>,
        /// Calendar year for Schedule FA (Form 67 uses the FY starting that April)
        #[arg(long)]
        year: Option<i32>,
        /// Your slab rate in percent, for the Form 67 credit limit
        #[arg(long, value_name = "PCT", default_value_t = 30.0)]
        slab: f64,
        /// Rate of tax withheld abroad on foreign dividends, in percent, as
        /// your broker's statement shows it [default: unknown, no credit]
        #[arg(long, value_name = "PCT")]
        withholding: Option<f64>,
        /// JSON output
        #[arg(long)]
        json: bool,
    },
    /// Advance tax quarterly instalment schedule under Section 211 / 234C (India)
    #[command(
        after_help = "Calculates quarterly instalments (15 Jun, 15 Sep, 15 Dec, 15 Mar) \
under Section 208 and 211, with Section 234C(1) capital-gains proviso protections."
    )]
    Advance {
        /// Financial year: 2025-26 or AY2026-27 [default: current FY]
        #[arg(long, value_name = "YEAR")]
        fy: Option<String>,
        /// An advance tax payment: AMOUNT, or DATE:AMOUNT (2025-06-14:3000).
        /// Repeat for each payment. Interest under Sec. 234C depends on the
        /// date; an AMOUNT without a date is assumed paid on time
        #[arg(long, value_name = "[DATE:]AMOUNT")]
        paid: Vec<String>,
        /// Save the --paid payments (dated) so later runs and the reminder count them
        #[arg(long)]
        record: bool,
        /// Add dividends and interest at this slab rate (percent), in the quarter received
        #[arg(long, value_name = "PCT")]
        slab: Option<f64>,
        /// JSON output
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum BackupCmd {
    /// Write portfolios, goals, watchlist, alerts, notes and config.toml to an encrypted file
    Export {
        /// Backup file [default: stockwise-YYYY-MM-DD.swbak]
        path: Option<std::path::PathBuf>,
        /// Read the passphrase from this open file descriptor (for scripts)
        #[arg(long, value_name = "N")]
        passphrase_fd: Option<u32>,
    },
    /// Check a backup, show what it would change, keep <file>.bak copies, then restore it
    Restore {
        path: std::path::PathBuf,
        /// Show what would be added or replaced without writing anything
        #[arg(long)]
        dry_run: bool,
        /// Read the passphrase from this open file descriptor (for scripts)
        #[arg(long, value_name = "N")]
        passphrase_fd: Option<u32>,
    },
}

/// Account fields `continuity add` and `continuity edit` share.
#[derive(Args, Clone, Default)]
struct ContinuityFields {
    /// Account number or id: only its last 4 digits are kept (••••1234)
    #[arg(long, value_name = "ID")]
    account_id: Option<String>,
    /// Where the account is held: IN, US, UK, ...
    #[arg(long, value_name = "CODE")]
    jurisdiction: Option<String>,
    /// Account type: demat, brokerage, ira, 401k, isa, sipp, nps, ppf, epf, bank, ...
    #[arg(long, value_name = "TYPE")]
    wrapper: Option<String>,
    /// Whether a nominee or beneficiary is registered with the institution
    #[arg(long, value_name = "yes|no", value_parser = clap::builder::BoolishValueParser::new())]
    nominee: Option<bool>,
    /// How to reach the institution or start a claim (passwords and keys are refused)
    #[arg(long, value_name = "TEXT")]
    notes: Option<String>,
    /// The StockWise portfolio this account holds: `default` or a named one
    #[arg(long, value_name = "NAME", value_parser = portfolio_name)]
    link_portfolio: Option<String>,
    /// Only that portfolio's lots saved under this broker account (zerodha, groww, ...)
    #[arg(long, value_name = "KEY")]
    lot_account: Option<String>,
}

impl ContinuityFields {
    fn into_change(self, institution: Option<String>, unlink: bool) -> continuity::AccountChange {
        continuity::AccountChange {
            institution,
            account_id: self.account_id,
            jurisdiction: self.jurisdiction,
            wrapper_type: self.wrapper,
            nominee: self.nominee,
            notes: self.notes,
            portfolio: if unlink {
                Some(None)
            } else {
                self.link_portfolio.map(Some)
            },
            lot_account: self.lot_account,
        }
    }
}

#[derive(Subcommand)]
enum ContinuityCmd {
    /// Record an account: institution, masked id, jurisdiction, type, nominee, claim notes
    Add {
        /// Short name for the account, e.g. zerodha or vanguard-ira
        name: String,
        /// Bank, broker, depository or fund house
        #[arg(long, value_name = "TEXT")]
        institution: String,
        #[command(flatten)]
        fields: ContinuityFields,
    },
    /// Change an account's fields (an empty value clears one)
    Edit {
        name: String,
        /// Bank, broker, depository or fund house
        #[arg(long, value_name = "TEXT")]
        institution: Option<String>,
        #[command(flatten)]
        fields: ContinuityFields,
        /// Stop linking the account to a portfolio
        #[arg(long, conflicts_with_all = ["link_portfolio", "lot_account"])]
        unlink_portfolio: bool,
    },
    /// Remove an account's record
    Remove { name: String },
    /// The recorded accounts (default: table)
    List {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Executor, tax adviser and where the backup and its passphrase are kept (no flags: show)
    Household {
        /// Executor or trusted person: name and how to reach them
        #[arg(long, value_name = "TEXT")]
        executor: Option<String>,
        /// Tax adviser or chartered accountant: name and how to reach them
        #[arg(long, value_name = "TEXT")]
        tax_adviser: Option<String>,
        /// Where the encrypted .swbak backups are kept
        #[arg(long, value_name = "TEXT")]
        backup_location: Option<String>,
        /// Where the backup passphrase is kept (never the passphrase itself)
        #[arg(long, value_name = "TEXT")]
        passphrase_location: Option<String>,
    },
    /// Red flags: no nominee, holdings no account covers, US estate-tax exposure (exit 1 on a red flag)
    Check {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Write a printable dossier with no secrets: accounts, contacts, allocation, restore steps
    Export {
        /// File to write (`-` for standard output) [default: stockwise-dossier-YYYY-MM-DD.md]
        #[arg(short, long, value_name = "PATH")]
        output: Option<std::path::PathBuf>,
        /// md or html [default: from the --output extension, else md]
        #[arg(long, value_enum, ignore_case = true)]
        format: Option<continuity::DossierFormat>,
        /// Leave amounts out: shares of each currency and holding counts only
        #[arg(long)]
        redact_amounts: bool,
        /// Replace an existing file that is not a dossier
        #[arg(long)]
        force: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum JournalFormat {
    /// beancount (.beancount)
    Beancount,
    /// hledger (.journal)
    Hledger,
}

#[derive(Clone, Copy, ValueEnum)]
enum ExportCountry {
    /// India: ITR Schedule CG / Schedule 112A
    #[value(alias = "india")]
    In,
    /// United States: Form 8949 and Schedule D totals
    #[value(alias = "usa")]
    Us,
    /// United Kingdom: SA108 worksheet (same day, 30 days, Section 104)
    Uk,
    /// Canada: Schedule 3 worksheet (adjusted cost base, superficial losses)
    #[value(alias = "canada")]
    Ca,
}

#[derive(Subcommand)]
enum GoalCmd {
    /// Monthly SIP for a target corpus: horizon-matched return, tax at redemption, outcome bands
    Sip {
        /// Target corpus: 1cr, 50L, 2500000, ...
        #[arg(long, value_parser = goal_amount)]
        target: f64,
        #[command(flatten)]
        horizon: GoalHorizon,
        /// Expected annual return, in percent (default: matched to the horizon)
        #[arg(long = "return", value_name = "PCT", value_parser = return_pct)]
        return_pct: Option<f64>,
        /// The target is in today's money and grows by this yearly inflation, in percent
        #[arg(long, value_name = "PCT", value_parser = inflation_pct)]
        inflation: Option<f64>,
        #[command(flatten)]
        tax: GoalTaxFlags,
        /// The target is what must be left after tax and exit load
        #[arg(long)]
        net: bool,
        /// Move to the short-term rate over the last 24 months (goals over 60 months)
        #[arg(long)]
        glide_path: bool,
        #[command(flatten)]
        sip: GoalSipFlags,
        #[command(flatten)]
        link: GoalLink,
    },
    /// Retirement corpus for today's monthly expenses, and the SIP that builds it
    Retire {
        /// Monthly expenses in today's money: 80000, 80k, 1.2L, ...
        #[arg(long, value_parser = goal_amount)]
        monthly_expense: f64,
        /// Years until you retire (1-60)
        #[arg(long, value_parser = goal_years)]
        years_to_retire: u32,
        /// Years the corpus must last (1-60)
        #[arg(long, value_parser = goal_years)]
        years_in_retirement: u32,
        /// Yearly inflation of your expenses, in percent
        #[arg(long, value_name = "PCT", default_value_t = 6.0, value_parser = inflation_pct)]
        inflation: f64,
        /// Annual return until retirement, in percent
        #[arg(long, value_name = "PCT", default_value_t = 12.0, value_parser = return_pct)]
        return_pre: f64,
        /// Annual return on the corpus during retirement, in percent
        #[arg(long, value_name = "PCT", default_value_t = 7.0, value_parser = return_pct)]
        return_post: f64,
        /// Pension, rent or other income in today's money that offsets expenses
        #[arg(long, value_parser = goal_amount)]
        monthly_income: Option<f64>,
        /// Extra years the corpus must last
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(0..=40))]
        buffer_years: u32,
        /// Amount to leave at the end, in today's money
        #[arg(long, value_parser = goal_amount)]
        legacy: Option<f64>,
        #[command(flatten)]
        sip: GoalSipFlags,
        #[command(flatten)]
        link: GoalLink,
    },
    /// Education cost in N years, grown by education inflation, and the SIP that pays it
    Education {
        /// Cost in today's money: 25L, 40 lakh, 1.2cr, ...
        #[arg(long, value_parser = goal_amount)]
        cost: f64,
        #[command(flatten)]
        horizon: GoalHorizon,
        /// Yearly education inflation, in percent
        #[arg(long, value_name = "PCT", default_value_t = 8.0, value_parser = inflation_pct)]
        inflation: f64,
        /// Expected annual return, in percent (default: matched to the horizon)
        #[arg(long = "return", value_name = "PCT", value_parser = return_pct)]
        return_pct: Option<f64>,
        #[command(flatten)]
        tax: GoalTaxFlags,
        #[arg(long)]
        net: bool,
        #[arg(long)]
        glide_path: bool,
        #[command(flatten)]
        sip: GoalSipFlags,
        #[command(flatten)]
        link: GoalLink,
    },
    /// How long a corpus lasts under monthly withdrawals: equity SWP tax vs FD interest tax
    Swp {
        /// Corpus: 1cr, 80L, ... (or --from-portfolio / --holdings)
        #[arg(long, value_parser = goal_amount, required_unless_present_any = ["from_portfolio", "holdings"])]
        corpus: Option<f64>,
        /// Monthly withdrawal in today's money
        #[arg(long, value_parser = goal_amount)]
        withdrawal: f64,
        /// Yearly rise of the withdrawal, in percent
        #[arg(long, value_name = "PCT", default_value_t = 6.0, value_parser = inflation_pct)]
        inflation: f64,
        /// Annual return of the corpus, in percent
        #[arg(long = "return", value_name = "PCT", default_value_t = 10.0, value_parser = return_pct)]
        return_pct: f64,
        /// Years to look ahead (1-60)
        #[arg(long, default_value_t = 30, value_parser = goal_years)]
        years: u32,
        /// FD interest rate for the comparison, in percent
        #[arg(long, value_name = "PCT", default_value_t = 7.0, value_parser = return_pct)]
        fd_return: f64,
        /// Your income-tax slab rate, in percent
        #[arg(long, value_name = "PCT", default_value_t = 30.0, value_parser = slab_pct)]
        slab: f64,
        /// What the corpus cost, when you know it (default: its value)
        #[arg(long, value_parser = goal_amount)]
        cost: Option<f64>,
        #[command(flatten)]
        link: GoalLink,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Size an emergency reserve, compare it with liquid money and plan the build-up
    Emergency {
        /// Monthly expenses: 60000, 60k, ...
        #[arg(long, value_parser = goal_amount)]
        monthly_expense: f64,
        /// Months of expenses to hold
        #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u32).range(1..=36))]
        months_cover: u32,
        /// Time to build it: 12mo, 18mo, 2y
        #[arg(long, default_value = "12mo", value_parser = goal_duration)]
        horizon: u32,
        /// Liquid money already set aside
        #[arg(long, value_parser = goal_amount)]
        savings: Option<f64>,
        /// Annual return of the liquid money (default: the short-term baseline)
        #[arg(long = "return", value_name = "PCT", value_parser = return_pct)]
        return_pct: Option<f64>,
        #[command(flatten)]
        link: GoalLink,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Prepay a loan or invest in a SIP: interest and tenure saved against after-tax SIP outcomes
    Prepay {
        /// Loan principal outstanding
        #[arg(long, value_parser = goal_amount)]
        principal: f64,
        /// Loan interest rate, in percent a year
        #[arg(long, value_name = "PCT", value_parser = percent_0_to_50)]
        loan_rate: f64,
        /// Months left on the loan
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=720))]
        remaining_months: u32,
        /// Extra amount to put in every month
        #[arg(long, value_parser = goal_amount, required_unless_present = "lump_sum")]
        extra: Option<f64>,
        /// One-off amount to put in today
        #[arg(long, value_parser = goal_amount)]
        lump_sum: Option<f64>,
        /// Annual return of the SIP (default: matched to the loan's remaining term)
        #[arg(long = "return", value_name = "PCT", value_parser = return_pct)]
        return_pct: Option<f64>,
        #[command(flatten)]
        tax: GoalTaxFlags,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Save a goal in goals.json
    Add {
        name: String,
        #[arg(long, value_parser = goal_amount)]
        target: f64,
        /// Due date: YYYY-MM or YYYY-MM-DD
        #[arg(long, value_name = "YYYY-MM[-DD]")]
        by: String,
        /// Yearly inflation in percent; the target is then in today's money
        #[arg(long, value_name = "PCT", value_parser = inflation_pct)]
        inflation: Option<f64>,
        /// Holdings that count towards it: MF:122639,NIFTYBEES
        #[arg(long, value_delimiter = ',')]
        holdings: Vec<String>,
        /// Annual return to plan with (default: matched to the horizon)
        #[arg(long = "return", value_name = "PCT", value_parser = return_pct)]
        return_pct: Option<f64>,
    },
    /// Saved goals with live funded share and the SIP still needed
    #[command(alias = "ls")]
    List {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// One saved goal in full
    Show {
        name: String,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Remove a saved goal
    #[command(alias = "rm")]
    Remove { name: String },
}

/// The horizon of a goal: exactly one of these.
#[derive(Args, Clone)]
#[group(required = true, multiple = false)]
struct GoalHorizon {
    /// Years to the goal (1-60)
    #[arg(long, value_parser = goal_years)]
    years: Option<u32>,
    /// Months to the goal (1-720)
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=720))]
    months: Option<u32>,
    /// A horizon such as 6mo, 18mo or 2y
    #[arg(long, value_parser = goal_duration)]
    horizon: Option<u32>,
    /// A target date: YYYY-MM or YYYY-MM-DD
    #[arg(long, value_name = "YYYY-MM[-DD]")]
    by: Option<String>,
}

impl GoalHorizon {
    fn months(&self) -> anyhow::Result<u32> {
        if let Some(y) = self.years {
            return Ok(y * 12);
        }
        if let Some(m) = self.months.or(self.horizon) {
            return Ok(m);
        }
        let by = self.by.as_deref().expect("clap requires a horizon");
        goals::months_until(chrono::Local::now().date_naive(), by).map_err(anyhow::Error::msg)
    }
}

/// How a redemption is taxed.
#[derive(Args, Clone, Copy)]
struct GoalTaxFlags {
    /// Fund kind for tax: equity, arbitrage, debt or none (default: matched to the horizon)
    #[arg(long, value_enum, ignore_case = true)]
    tax: Option<goals::TaxKind>,
    /// Your income-tax slab rate for debt funds and FDs, in percent (default 30; US 24)
    #[arg(long, value_name = "PCT", value_parser = slab_pct)]
    slab: Option<f64>,
    /// Exit load on units held under 12 months, in percent (default: 1 for equity in India)
    #[arg(long, value_name = "PCT", value_parser = percent_0_to_50)]
    exit_load: Option<f64>,
}

/// Count holdings from the portfolio towards the goal.
#[derive(Args, Clone, Default)]
struct GoalLink {
    /// Use the portfolio's value as existing savings
    #[arg(long)]
    from_portfolio: bool,
    /// Use only these holdings: MF:122639,NIFTYBEES
    #[arg(long, value_delimiter = ',')]
    holdings: Vec<String>,
}

/// SIP options shared by every goal.
#[derive(Args, Clone, Copy)]
struct GoalSipFlags {
    /// Raise the SIP by this percent every year
    #[arg(long, value_name = "PCT", default_value_t = 0.0, value_parser = step_up_pct)]
    step_up: f64,
    /// Money already invested towards the goal (grows at the same return)
    #[arg(long, value_parser = goal_amount)]
    savings: Option<f64>,
    #[command(flatten)]
    out: JsonOutput,
}

fn goal_amount(s: &str) -> Result<f64, String> {
    goals::parse_amount(s)
}

fn goal_years(s: &str) -> Result<u32, String> {
    match s.trim().parse::<u32>() {
        Ok(y) if (1..=60).contains(&y) => Ok(y),
        _ => Err(format!(
            "`{s}` must be a whole number of years from 1 to 60"
        )),
    }
}

fn goal_duration(s: &str) -> Result<u32, String> {
    goals::parse_duration(s)
}

fn residence_arg(s: &str) -> Result<tax::Country, String> {
    tax::Country::parse(s).ok_or_else(|| format!("expected in, us, uk or ca, got `{s}`"))
}

fn slab_pct(s: &str) -> Result<f64, String> {
    percent_between(s, 0.0, 50.0)
}

fn percent_0_to_50(s: &str) -> Result<f64, String> {
    percent_between(s, 0.0, 50.0)
}

fn percent_0_to_100(s: &str) -> Result<f64, String> {
    percent_between(s, 0.0, 100.0)
}

fn max_stock_weight_arg(s: &str) -> Result<f64, String> {
    percent_between(s, 1.0, 100.0)
}

fn risk_pct_arg(s: &str) -> Result<f64, String> {
    match s.trim().trim_end_matches('%').parse::<f64>() {
        Ok(v) if v > 0.0 && v <= 100.0 => Ok(v),
        _ => Err(format!(
            "`{s}` must be a percentage above 0 and at most 100"
        )),
    }
}

fn percent_between(s: &str, lo: f64, hi: f64) -> Result<f64, String> {
    match s.trim().trim_end_matches('%').parse::<f64>() {
        Ok(v) if (lo..=hi).contains(&v) => Ok(v),
        _ => Err(format!("`{s}` must be a percentage from {lo} to {hi}")),
    }
}

fn return_pct(s: &str) -> Result<f64, String> {
    percent_between(s, 0.0, 50.0)
}

fn inflation_pct(s: &str) -> Result<f64, String> {
    percent_between(s, 0.0, 30.0)
}

fn step_up_pct(s: &str) -> Result<f64, String> {
    percent_between(s, 0.0, 50.0)
}

/// A 3-letter currency code, upper-cased.
fn currency_code(s: &str) -> Result<String, String> {
    if s.len() == 3 && s.chars().all(|c| c.is_ascii_alphabetic()) {
        Ok(s.to_uppercase())
    } else {
        Err(format!("'{s}' is not a 3-letter currency code"))
    }
}

#[derive(Subcommand)]
enum IncomeAction {
    /// Upcoming ex-dividend and payment dates for held and watchlisted stocks
    Upcoming {
        /// How many days ahead to look (default: 60)
        #[arg(long, default_value = "60", value_parser = clap::value_parser!(u32).range(1..=365))]
        days: u32,
        #[command(flatten)]
        out: TableOutput,
    },
}

#[derive(Subcommand)]
enum WatchCmd {
    /// Add tickers to the watchlist
    Add {
        #[arg(required = true, num_args = 1..)]
        symbols: Vec<String>,
        /// Save even if Yahoo Finance does not know the ticker
        #[arg(long)]
        force: bool,
    },
    /// Remove tickers from the watchlist
    #[command(alias = "rm")]
    Remove {
        #[arg(required = true, num_args = 1..)]
        symbols: Vec<String>,
    },
    /// Show the watchlist with live prices
    #[command(alias = "list")]
    Show {
        #[command(flatten)]
        out: TableOutput,
    },
}

const ALERT_ADD_HELP: &str = "\
Conditions (NUMBER is what follows the condition):
  above / below PRICE         live price at or beyond a level
  rsi-below / rsi-above LEVEL RSI (14-day, or --period) at or beyond LEVEL
  cross-above-sma / cross-below-sma DAYS
  cross-above-ema / cross-below-ema DAYS
                              daily close crosses the moving average (fires on
                              the crossing day only)
  breakout-high / breakdown-low DAYS
                              close beyond the previous DAYS-day high / low
  change-above / change-below PCT
                              day change of +PCT% or more / -PCT% or less
  volume-spike MULTIPLE       volume at least MULTIPLE x its 20-day (--period)
                              average
  results-in DAYS             results due within DAYS days (see `calendar`)

Technical conditions use daily bars, updated with the live price.

Examples:
  stockwise alert add TCS above 4200
  stockwise alert add INFY rsi-below 30
  stockwise alert add RELIANCE cross-above-sma 200
  stockwise alert add AAPL -m us breakout-high 52
  stockwise alert add HDFCBANK change-below 3
  stockwise alert add TCS results-in 7";

const CALENDAR_HELP: &str = "\
Results and earnings dates, ex-dividend and payment dates come from Yahoo
Finance. For Indian stocks, NSE board meetings and corporate actions add filed
results dates, dividends, splits and bonus issues. Answers are cached for a day.

Examples:
  stockwise calendar
  stockwise calendar --holdings --days 14
  stockwise calendar TCS INFY
  stockwise calendar AAPL MSFT -m us --json";

#[derive(Subcommand)]
enum AlertCmd {
    /// Alert on a price level or a technical condition, e.g. `alert add TCS rsi-below 30`
    #[command(after_help = ALERT_ADD_HELP)]
    Add {
        symbol: String,
        #[arg(value_enum, ignore_case = true)]
        condition: AlertWhen,
        /// The condition's number: a price, RSI level, days, percent or multiple
        #[arg(allow_negative_numbers = true)]
        target: f64,
        /// RSI period (default 14) or volume-average length (default 20)
        #[arg(long, value_parser = clap::value_parser!(u32).range(2..=200))]
        period: Option<u32>,
        /// Save even if Yahoo Finance does not know the ticker
        #[arg(long)]
        force: bool,
        /// Crosses and breakouts: judge completed sessions only, not the intraday price
        #[arg(long)]
        on_close: bool,
        /// Price levels: notify only when the price crosses the level (not while it stays beyond)
        #[arg(long)]
        cross: bool,
    },
    /// Remove an alert by its number from `alert list`
    #[command(alias = "rm")]
    Remove { index: usize },
    /// Check all alerts against live prices
    Check {
        #[command(flatten)]
        out: TableOutput,
    },
    /// Keep checking alerts while their market is open; notify each trigger once
    Watch {
        /// Seconds between checks
        #[arg(long, default_value = "60", value_parser = clap::value_parser!(u64).range(10..))]
        interval: u64,
        /// Check every alert once (any time of day) and exit — for cron
        #[arg(long)]
        once: bool,
    },
    /// List alerts
    #[command(alias = "show")]
    List {
        #[command(flatten)]
        out: TableOutput,
    },
}

#[derive(Subcommand)]
enum SimCmd {
    /// Start a paper session with the bot's picks
    Start {
        /// Paper capital (default 25000)
        amount: Option<f64>,
        /// Target return in percent
        target: Option<f64>,
    },
    /// Live P&L of the open session, after estimated charges
    Status,
    /// Settle open sessions from each day's 5-minute bars (stop or target first?)
    Settle {
        /// Settle today's session before the close, at the latest bar
        #[arg(long)]
        now: bool,
    },
    /// Past sessions, charges paid and a paper-record rating
    #[command(alias = "stats")]
    History {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Delete all simulator history (a backup is kept)
    Reset {
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
    /// Historical replay: trade a past market day by day, the future hidden
    #[command(after_help = REPLAY_HELP)]
    Replay {
        #[command(subcommand)]
        action: ReplayCmd,
    },
    /// Goal-based challenges over a replay or live paper sessions
    Challenge {
        #[command(subcommand)]
        action: ChallengeCmd,
    },
    /// Your badges, streaks and best scores
    Profile {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Shareable card of your last finished run (text, or SVG with --svg)
    Card {
        /// Write the card as an SVG image to FILE
        #[arg(long, value_name = "FILE")]
        svg: Option<std::path::PathBuf>,
        /// Also print the text card (the default without --svg)
        #[arg(long)]
        text: bool,
    },
    /// Paper deployments from `backtest --deploy-paper`: list, show, run, stop, remove
    Deploy {
        #[command(subcommand)]
        action: DeployCmd,
    },
    /// A paper deployment's live Sharpe, win rate, drawdown and slippage vs its backtest
    Drift {
        /// Deployment name
        name: String,
        #[command(flatten)]
        out: JsonOutput,
    },
}

#[derive(Subcommand)]
enum DeployCmd {
    /// Every paper deployment with its live return
    #[command(alias = "ls")]
    List {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// A deployment's settings, paper account, open positions and fills
    Show {
        name: String,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Fetch new closed bars and advance one deployment, or all active ones
    Run {
        name: Option<String>,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Stop trading a deployment; its paper account is kept
    Stop { name: String },
    /// Delete a deployment and its paper account
    #[command(alias = "rm")]
    Remove {
        name: String,
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
    },
}

const IPO_HELP: &str = "\
Examples:
  stockwise ipo                          open, upcoming and recent IPOs, a verdict per issue
  stockwise ipo --board sme              SME issues only
  stockwise ipo BCSSL                    verdict, listing model, valuation, allotment odds
  stockwise ipo BCSSL --capital 2.5L     what ₹2.5 lakh buys: odds and expected value
  stockwise ipo BCSSL --rhp-template     the RHP figures file to fill in for the valuation
  stockwise ipo review --since 1y        how past verdicts did on listing day and after
  stockwise ipo calibrate                refit the listing-day model on past NSE issues
  stockwise ipo --json                   the board as JSON

Verdicts: APPLY, APPLY – SELL ON LISTING, WAIT (with the QIB level that would turn it
into APPLY), AVOID or NO CALL (data coverage below 60%). Rules: docs/methodology.md,
\"IPO verdicts\". Data comes from NSE's IPO pages (with BSE's public-issue pages
filling fields NSE lacks), the RHP figures you save, live peer quotes and Yahoo
prices; GMP is unofficial press chatter and only ever a red flag.
A rule-based educational signal, not investment advice. The RHP is the source document.";

#[derive(Subcommand, Debug, Clone)]
enum IpoCmd {
    /// How past IPO verdicts did: listing-day and 3-month returns per verdict, vs NIFTY 50
    Review {
        /// How far back: 90d, 6m, 1y
        #[arg(long, default_value = "1y", value_parser = picks_log::parse_days)]
        since: u32,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Refit the listing-day model on past NSE mainboard issues (or a CSV of them)
    Calibrate {
        /// CSV with symbol, listing_date, issue_price, qib_x, nii_x, retail_x
        /// [, listing_open, listing_close]; prices missing are fetched from Yahoo
        #[arg(long)]
        csv: Option<std::path::PathBuf>,
        /// Earliest listing date to use (YYYY-MM-DD; default three years ago)
        #[arg(long)]
        since: Option<chrono::NaiveDate>,
        /// Save the fit as ipo_model.json in the data directory (verdicts then use it)
        #[arg(long)]
        save: bool,
        /// Print the fit as the constant for src/ipo_model.rs
        #[arg(long)]
        print_const: bool,
        /// Print JSON instead of text
        #[arg(long)]
        json: bool,
    },
}

/// Which IPO boards `stockwise ipo` lists.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum IpoBoard {
    All,
    Mainboard,
    Sme,
}

impl From<IpoBoard> for ipo::BoardFilter {
    fn from(b: IpoBoard) -> Self {
        match b {
            IpoBoard::All => ipo::BoardFilter::All,
            IpoBoard::Mainboard => ipo::BoardFilter::Mainboard,
            IpoBoard::Sme => ipo::BoardFilter::Sme,
        }
    }
}

const REPLAY_HELP: &str = "\
Examples:
  stockwise sim replay list
  stockwise sim replay start covid-crash-2020
  stockwise sim replay buy RELIANCE 20 --stop 1250 --target 1600
  stockwise sim replay next 5
  stockwise sim replay chart index
  stockwise sim replay end
  stockwise -m us sim replay start --from 2022-01-03 --to 2022-06-30 --symbols AAPL,MSFT,XOM

Prices come from daily history fetched once at the start; you only ever see bars up
to the replay date. Orders fill at the next day's open with the backtest cost models.
Paper money only — not financial advice. Guide: docs/simulator.md";

#[derive(Subcommand)]
enum ReplayCmd {
    /// The built-in scenarios
    #[command(alias = "scenarios")]
    List {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Start a replay: a scenario name, or --from/--to/--symbols
    Start {
        /// covid-crash-2020, gfc-2008, adani-2023, dotcom-2000, bull-run-2021, rate-hikes-2022, or file:PATH.toml
        #[arg(
            required_unless_present_all = ["from", "to"],
            conflicts_with_all = ["from", "to", "symbols", "benchmark"]
        )]
        scenario: Option<String>,
        /// First day of a custom replay (YYYY-MM-DD)
        #[arg(long, value_parser = replay_date, requires = "to")]
        from: Option<chrono::NaiveDate>,
        /// Last day of a custom replay (YYYY-MM-DD, in the past)
        #[arg(long, value_parser = replay_date, requires = "from")]
        to: Option<chrono::NaiveDate>,
        /// Stocks for a custom replay, e.g. TCS,INFY,HDFCBANK
        #[arg(long, value_delimiter = ',', num_args = 1..)]
        symbols: Vec<String>,
        /// Benchmark of a custom replay [default: ^NSEI, or ^GSPC with -m us]
        #[arg(long)]
        benchmark: Option<String>,
        /// Paper capital [default: the scenario's, 100000]
        #[arg(long, value_parser = capital)]
        capital: Option<f64>,
        /// Trading costs; auto = India delivery for INR stocks, US otherwise
        #[arg(long, default_value = "auto", value_parser = ["auto", "none", "in-delivery", "in-intraday", "us"])]
        costs: String,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Move forward one or more trading days
    Next {
        /// Trading days to move [default: 1]
        #[arg(default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=1000))]
        days: u32,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Queue a buy for the next day's open
    Buy {
        symbol: String,
        #[arg(value_parser = clap::value_parser!(u64).range(1..))]
        qty: u64,
        /// Stop-loss price: sell if the price falls to it
        #[arg(long, value_parser = level)]
        stop: Option<f64>,
        /// Target price: sell if the price rises to it
        #[arg(long, value_parser = level)]
        target: Option<f64>,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Queue a sell for the next day's open [default: the whole position]
    Sell {
        symbol: String,
        #[arg(value_parser = clap::value_parser!(u64).range(1..))]
        qty: Option<u64>,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Cancel a pending order [default: all of them]
    Cancel {
        /// Order number from `sim replay status`
        id: Option<u32>,
    },
    /// Change a position's stop-loss or target
    Set {
        symbol: String,
        #[arg(long, value_parser = level)]
        stop: Option<f64>,
        #[arg(long, value_parser = level)]
        target: Option<f64>,
    },
    /// Account, positions, orders and the market on the replay date
    Status {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Price chart up to the replay date: a stock, or `index`
    Chart {
        symbol: String,
        /// Trading days to show
        #[arg(long, default_value_t = 60)]
        days: usize,
    },
    /// Finish the replay: scorecard, badges and what happened next
    End {
        #[command(flatten)]
        out: JsonOutput,
    },
}

#[derive(Subcommand)]
enum ChallengeCmd {
    /// The built-in challenges
    List {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Start a challenge: inside the running replay, or over live paper sessions
    Start {
        /// beat-the-index, steady-hands, position-limit, stop-loss, sip-discipline, crash-survivor, or file:PATH.toml
        name: String,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Progress, rules and anything broken so far
    Status {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// End the challenge now and see the result
    End {
        #[command(flatten)]
        out: JsonOutput,
    },
}

fn replay_date(s: &str) -> Result<chrono::NaiveDate, String> {
    chrono::NaiveDate::parse_from_str(s.trim(), "%Y-%m-%d")
        .map_err(|_| format!("`{s}`: use YYYY-MM-DD, e.g. 2020-02-03"))
}

/// A stop-loss or target price.
fn level(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 => Ok(v),
        _ => Err(format!("`{s}` must be a price above 0")),
    }
}

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
struct ProfileArgs {
    #[command(subcommand)]
    action: Option<ProfileCmd>,
    #[command(flatten)]
    out: JsonOutput,
}

#[derive(Subcommand)]
enum ProfileCmd {
    /// Show current effective investor profile and personal guardrails
    #[command(alias = "status")]
    Show {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Set investor profile mode and personal guardrails in config.toml
    Set {
        /// Mode archetype (passive, active, ultra, or mode:risk like active:high)
        mode: Option<config::ProfileSpec>,
        /// Risk level for active mode (low, med, high)
        #[arg(long, value_enum, ignore_case = true)]
        risk: Option<config::RiskLevel>,
        /// Income tax slab rate in percent (0 to 50)
        #[arg(long = "tax-slab", value_name = "PCT", value_parser = slab_pct)]
        tax_slab: Option<f64>,
        /// Income tax regime: new or old
        #[arg(long = "tax-regime", value_enum, ignore_case = true)]
        tax_regime: Option<config::TaxRegime>,
        /// Default goal horizon in years (1 to 60)
        #[arg(long = "horizon-years", value_parser = goal_years)]
        horizon_years: Option<u32>,
        /// Maximum single-stock allocation guardrail percentage (1.0 to 100.0)
        #[arg(long = "max-stock-weight", value_name = "PCT", value_parser = max_stock_weight_arg)]
        max_stock_weight: Option<f64>,
        /// Maximum total small-cap allocation guardrail percentage (0.0 to 100.0)
        #[arg(long = "max-smallcap-weight", value_name = "PCT", value_parser = percent_0_to_100)]
        max_smallcap_weight: Option<f64>,
        /// Maximum risk per trade as a percentage of capital (0.0 < risk <= 100.0)
        #[arg(long = "risk-per-trade", value_name = "PCT", value_parser = risk_pct_arg)]
        risk_per_trade: Option<f64>,
        /// Country of tax residence (in, us, uk, ca): decides holding periods and tax rules
        #[arg(long, value_name = "COUNTRY", value_parser = residence_arg)]
        residence: Option<tax::Country>,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Reset [profile] in config.toml to commented defaults
    Reset,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the config file path (it may not exist yet)
    Path,
    /// Effective settings and where each comes from: flag, env, config file, or default
    Show {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Write a commented config template to the config file path
    Init {
        /// Replace an existing config file
        #[arg(long)]
        force: bool,
    },
}

/// `--json` / `--csv` for commands that print a table.
#[derive(Args, Clone, Copy, Debug, Default)]
struct TableOutput {
    /// Print JSON instead of a table
    #[arg(long, conflicts_with = "csv")]
    json: bool,
    /// Print CSV (RFC 4180, header row first) instead of a table
    #[arg(long)]
    csv: bool,
}

/// `--json` for commands whose output is more than one table.
#[derive(Args, Clone, Copy, Default)]
struct JsonOutput {
    /// Print JSON instead of text
    #[arg(long)]
    json: bool,
}

impl From<TableOutput> for Format {
    fn from(o: TableOutput) -> Self {
        Format::from_flags(o.json, o.csv)
    }
}

impl From<JsonOutput> for Format {
    fn from(o: JsonOutput) -> Self {
        Format::from_flags(o.json, false)
    }
}

impl TableOutput {
    /// Flags given on either the parent (`portfolio --json`) or the action
    /// (`portfolio show --json`).
    fn or(self, other: TableOutput) -> Format {
        Format::from_flags(self.json || other.json, self.csv || other.csv)
    }
}

/// Months for an MF period such as `6mo`, `3y` or `max` (validated here,
/// converted again in the handler).
fn mf_period(s: &str) -> Result<String, String> {
    funds::parse_period(s).map(|_| s.trim().to_lowercase())
}

const STATUSBAR_HELP: &str = "\
Prints one compact line such as `▲ ₹+12.3k (+0.8%) · RELIANCE +1.2% · TCS −0.4%`:
the portfolio's day change, then its largest holdings and watchlist symbols.
It answers from statusbar_cache.json in the data directory and fetches at most
once per --refresh seconds, within 3 s; on failure the cached line is shown
with `(as of HH:MM)`. With every market closed it fetches the close once.

Formats:
  tmux        #[fg=green]…#[default] colour codes
  waybar      {\"text\",\"tooltip\",\"class\"}; class is up, down, flat or stale
  sketchybar  label='…' label.color=0xAARRGGBB, for
              eval \"sketchybar --set $NAME $(stockwise statusbar --format sketchybar)\"
  starship    plain text, no colour codes
  json        portfolio value and day change, rows, as_of, stale

Examples:
  set -g status-right '#(stockwise statusbar)'          in ~/.tmux.conf
  stockwise statusbar --format waybar --max 2
  stockwise statusbar --symbols RELIANCE,TCS --format starship
  stockwise statusbar -m us --symbols AAPL,MSFT --refresh 120

docs/commands.md has waybar, sketchybar and starship snippets.";

const COMMODITY_HELP: &str = "\
Spot is the COMEX front-month future (Yahoo GC=F / SI=F) converted at USD/INR:
international prices, before Indian import duty and GST. MCX futures have no
free public feed. With -m commodity, GOLD and SILVER resolve to GC=F and SI=F
and other bare tickers to NSE (GOLDBEES → GOLDBEES.NS), so history, chart,
technical and alerts work on them too.

Examples:
  stockwise commodity                       gold and silver in ₹/g, ₹/10 g, ₹/kg and USD/oz
  stockwise commodity sgb                   Sovereign Gold Bonds vs gold spot
  stockwise commodity etfs --csv            gold and silver ETFs on NSE
  stockwise commodity futures --json        COMEX gold and silver contracts
  stockwise history gold -m commodity -p 1y
  stockwise alert add silver above 60 -m commodity";

const BONDS_HELP: &str = "\
Yields come from CCIL's tenor-wise indicative yields (RBI's benchmarks when
CCIL is unavailable), cached for 6 hours. The outstanding list is RBI's.
Neither publishes prices of individual G-secs, and NSE's live debt quotes have
no documented API, so StockWise does not show bond prices: enter the price
your broker shows in `bonds calc`.

Examples:
  stockwise bonds                                 benchmark yields, incl. India 10Y
  stockwise bonds list 2033                       G-secs maturing in 2033
  stockwise bonds calc 718GS2033 --price 101.25   yield to maturity
  stockwise bonds calc \"6.94% GS 2036\" --ytm 7.4  price for a yield
  stockwise bonds calc --coupon 7.1 --maturity 2034-04-08 --price 99.5
  stockwise bonds calc --tbill --maturity 2027-01-14 --price 98.6";

#[derive(Subcommand, Debug, Clone)]
enum PicksCmd {
    /// How past lists did: each logged pick since it was first listed, against the benchmark
    Review {
        /// How far back: 90d, 12w, 6m, 1y
        #[arg(long, default_value = "90d", value_parser = picks_log::parse_days)]
        since: u32,
        /// Which lists: long or short
        #[arg(long, value_enum, ignore_case = true, default_value = "long")]
        horizon: picks::Horizon,
        /// Only picks ranked N or better in their list (15 for the default list)
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
        top: Option<u64>,
        #[command(flatten)]
        out: TableOutput,
    },
}

#[derive(Subcommand, Debug, Clone)]
enum FundamentalCmd {
    /// Calculate Piotroski 9-Point F-Score and Altman Z-Score with full formula breakdown
    Score {
        symbol: String,
        #[arg(long)]
        json: bool,
        /// Explain how to interpret the Piotroski 9-point F-Score and Altman Z-Score
        #[arg(long)]
        explain: bool,
    },
}

#[derive(Subcommand)]
enum CommodityCmd {
    /// Gold and silver spot: USD per troy ounce and ₹ per gram, 10 g and kg (before duty and GST)
    Spot {
        #[command(flatten)]
        out: TableOutput,
    },
    /// Gold and silver futures — COMEX via Yahoo (MCX has no public feed)
    Futures {
        #[command(flatten)]
        out: TableOutput,
    },
    /// Gold and silver ETFs listed on NSE (GOLDBEES, SILVERBEES, ...)
    Etfs {
        #[command(flatten)]
        out: TableOutput,
    },
    /// Sovereign Gold Bonds on NSE: price vs gold spot, maturity, 2.5% interest
    Sgb {
        #[command(flatten)]
        out: TableOutput,
    },
}

#[derive(Subcommand)]
enum BondsCmd {
    /// Benchmark yields by tenor: T-bills, G-secs (India 10Y) and SDLs
    Yields {
        #[command(flatten)]
        out: TableOutput,
    },
    /// Government of India securities outstanding (RBI); QUERY = maturity year or name
    List {
        /// A maturity year (2033), part of a name ("GS 2036"), an ISIN or an NSE symbol
        query: Option<String>,
        #[command(flatten)]
        out: TableOutput,
    },
    /// Price ↔ yield to maturity, accrued interest and duration for a G-sec or T-bill
    #[command(group(clap::ArgGroup::new("input").required(true).args(["price", "ytm"])))]
    Calc {
        /// The security: NSE symbol (718GS2033), name ("7.18% GS 2033") or ISIN, looked up in RBI's list
        #[arg(required_unless_present = "maturity")]
        security: Option<String>,
        /// Annual coupon in percent (instead of looking the security up)
        #[arg(long, value_parser = coupon_pct)]
        coupon: Option<f64>,
        /// Maturity date, YYYY-MM-DD
        #[arg(long, value_parser = expiry_date)]
        maturity: Option<chrono::NaiveDate>,
        /// Price per ₹100 face value (clean, unless --dirty)
        #[arg(long, value_parser = bond_price)]
        price: Option<f64>,
        /// Yield to maturity in percent, to get the price
        #[arg(long, allow_negative_numbers = true)]
        ytm: Option<f64>,
        /// Settlement date, YYYY-MM-DD (default: today in India)
        #[arg(long, value_parser = expiry_date)]
        settle: Option<chrono::NaiveDate>,
        /// A Treasury bill: discount yield, no coupon
        #[arg(long, conflicts_with = "coupon")]
        tbill: bool,
        /// The --price includes accrued interest (NSE quotes G-secs dirty)
        #[arg(long, conflicts_with = "tbill")]
        dirty: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
}

fn coupon_pct(s: &str) -> Result<f64, String> {
    match s.trim().trim_end_matches('%').parse::<f64>() {
        Ok(v) if (0.0..=50.0).contains(&v) => Ok(v),
        _ => Err(format!("`{s}`: a coupon in percent, e.g. 7.18")),
    }
}

fn bond_price(s: &str) -> Result<f64, String> {
    match s.trim().parse::<f64>() {
        Ok(v) if v > 0.0 && v.is_finite() => Ok(v),
        _ => Err(format!("`{s}`: a price per ₹100 face value, e.g. 101.25")),
    }
}

fn expiry_date(s: &str) -> Result<chrono::NaiveDate, String> {
    derivatives::parse_expiry(s).ok_or_else(|| format!("`{s}`: use YYYY-MM-DD, e.g. 2026-10-27"))
}

#[derive(Subcommand)]
enum MfCmd {
    /// Find schemes by name, fund house or category, e.g. `mf search parag flexi direct`
    Search {
        #[arg(required = true, num_args = 1..)]
        query: Vec<String>,
        /// Maximum schemes to show
        #[arg(short = 'n', long, default_value_t = 25)]
        limit: usize,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Latest NAV from AMFI for one or more scheme codes
    Nav {
        /// AMFI scheme codes (from `mf search`)
        #[arg(required = true, num_args = 1..)]
        codes: Vec<u32>,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// NAV chart, 1M–10Y trailing returns (CAGR from 1Y) and drawdown
    History {
        /// AMFI scheme code
        code: u32,
        /// Chart period: 6mo, 1y, 3y, 5y, 10y, max, ...
        #[arg(short, long, default_value = "1y", value_parser = mf_period)]
        period: String,
        /// Print JSON (returns and every NAV in the period)
        #[arg(long)]
        json: bool,
    },
    /// Monthly SIP into a scheme from NAV history, with XIRR
    Sip {
        /// AMFI scheme code
        code: u32,
        /// Amount invested each month (₹)
        amount: f64,
        /// How far back the SIP starts: 1y, 3y, 5y, 10y, max, ...
        #[arg(short, long, default_value = "5y", value_parser = mf_period)]
        period: String,
        /// Print JSON instead of a chart
        #[arg(long)]
        json: bool,
    },
    /// Held Regular-plan funds vs their Direct twin: TER gap, yearly and 10-year cost, tax-free switch units
    Bleed {
        /// Gross annual return (percent, before TER) for the compounded 10-year figure
        #[arg(long = "return", value_name = "PERCENT", default_value_t = 10.0)]
        assumed_return: f64,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Rank a category's growth funds by 1Y/3Y/5Y return or expense ratio (bare: list categories)
    Screen {
        /// Category words, e.g. `flexi cap`, `elss`, `liquid`, `equity etf`
        category: Vec<String>,
        /// Which plans to include
        #[arg(long, value_enum, ignore_case = true, default_value = "direct")]
        plan: MfPlan,
        /// Rank by return horizon, or by expense ratio (`ter`, lowest first)
        #[arg(short, long, value_enum, default_value = "3y")]
        sort: MfSort,
        /// Only funds whose disclosed TER is at most this many percent, e.g. 1.0
        #[arg(long, value_name = "PERCENT", value_parser = max_ter)]
        max_ter: Option<f64>,
        /// Funds to show
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,
        /// Most funds to fetch history for (one request each, cached 12h)
        #[arg(long, default_value_t = 100)]
        max: usize,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Holdings and sector overlap of two funds/ETFs (Yahoo data: mainly US funds)
    Overlap {
        /// First fund or ETF ticker, e.g. SPY (with -m us)
        a: String,
        /// Second fund or ETF ticker, e.g. QQQ
        b: String,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum MfPlan {
    /// Direct plans (lower expense ratio)
    Direct,
    /// Regular plans (sold through distributors)
    Regular,
    /// Both
    All,
}

#[derive(Clone, Copy, ValueEnum)]
enum MfSort {
    #[value(name = "1y")]
    Y1,
    #[value(name = "3y")]
    Y3,
    #[value(name = "5y")]
    Y5,
    /// Total expense ratio, lowest first
    Ter,
}

fn max_ter(s: &str) -> Result<f64, String> {
    match s.trim().trim_end_matches('%').parse::<f64>() {
        Ok(v) if v.is_finite() && v > 0.0 && v <= 5.0 => Ok(v),
        _ => Err(format!(
            "`{s}`: a percentage above 0 and at most 5, e.g. 1.0"
        )),
    }
}

#[derive(Subcommand)]
enum OptionsCmd {
    /// Option chain: OI, volume, IV and greeks (NSE for India, Yahoo for -m us)
    Chain {
        /// NIFTY, BANKNIFTY, an F&O stock such as RELIANCE, or a US ticker with -m us
        symbol: String,
        /// Expiry date (default: nearest)
        #[arg(short, long, value_parser = expiry_date)]
        expiry: Option<chrono::NaiveDate>,
        /// Strikes each side of at-the-money (0 = all)
        #[arg(short = 'n', long, default_value_t = 10)]
        strikes: usize,
        /// Risk-free rate in percent for greeks (default 6.5 India, 4.0 US)
        #[arg(long)]
        rate: Option<f64>,
        /// Dividend yield in percent for greeks
        #[arg(long, default_value_t = 0.0)]
        div_yield: f64,
        /// Print JSON instead of tables
        #[arg(long)]
        json: bool,
    },
    /// Put/call ratio by open interest and volume, with the biggest OI strikes
    Pcr {
        symbol: String,
        /// Expiry date (default: nearest)
        #[arg(short, long, value_parser = expiry_date)]
        expiry: Option<chrono::NaiveDate>,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Open-interest analytics: PCR, Max Pain, top resistance/support walls, and institutional build-up classification
    #[command(alias = "open-interest")]
    Oi {
        symbol: String,
        /// Expiry date (default: nearest)
        #[arg(short, long, value_parser = expiry_date)]
        expiry: Option<chrono::NaiveDate>,
        /// Top N open-interest strikes to display (default: 5)
        #[arg(short = 'n', long, default_value_t = 5)]
        top: usize,
        /// Print JSON instead of formatted tables
        #[arg(long)]
        json: bool,
        /// Explain how to interpret PCR, Max Pain, OI Walls and LB/SC/SB/LU build-up
        #[arg(long)]
        explain: bool,
    },
    /// Max pain: the expiry price at which option buyers collect least
    #[command(alias = "max-pain")]
    Maxpain {
        symbol: String,
        /// Expiry date (default: nearest)
        #[arg(short, long, value_parser = expiry_date)]
        expiry: Option<chrono::NaiveDate>,
        /// Print JSON instead of a chart
        #[arg(long)]
        json: bool,
    },
    /// Payoff of a multi-leg position priced from the live chain: P/L chart,
    /// max profit/loss, breakevens, probability of profit, net greeks (no orders)
    #[command(
        after_help = "Legs: `buy|sell [QTY] call|put STRIKE [@PRICE]` or `buy|sell [QTY] stock [@PRICE]`.\n\
STRIKE is a listed strike or atm, atm+N, atm-N (N strikes from the money). Without @PRICE a\n\
leg is priced at the bid/ask mid, else the last trade (flagged `ltp`).\n\n\
Presets (around the at-the-money strike, W = --width, default two strike steps):\n  \
bull-call     buy call ATM, sell call ATM+W\n  \
bear-put      buy put ATM, sell put ATM-W\n  \
straddle      buy call and put ATM\n  \
strangle      buy put ATM-W, buy call ATM+W\n  \
iron-condor   sell put ATM-W and call ATM+W, buy put ATM-2W and call ATM+2W\n  \
butterfly     buy calls ATM-W and ATM+W, sell 2 calls ATM\n  \
covered-call  buy the underlying at spot, sell call ATM+W"
    )]
    Payoff {
        /// NIFTY, BANKNIFTY, SENSEX, an F&O stock, or a US ticker with -m us
        symbol: String,
        /// A leg, e.g. "buy call 24500" (repeat for each leg)
        #[arg(long = "leg", value_name = "LEG", value_parser = payoff::parse_leg)]
        legs: Vec<payoff::LegSpec>,
        /// A ready-made strategy around the at-the-money strike
        #[arg(short, long, value_enum)]
        strategy: Option<StrategyArg>,
        /// Strike distance for --strategy, in points (default: two strike steps)
        #[arg(short, long)]
        width: Option<f64>,
        /// Expiry date (default: nearest)
        #[arg(short, long, value_parser = expiry_date)]
        expiry: Option<chrono::NaiveDate>,
        /// Number of lots (each leg's quantity is multiplied by this)
        #[arg(short, long, default_value_t = 1)]
        lots: u32,
        /// Units per lot, when the chain does not show it (e.g. BSE after hours)
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        lot_size: Option<u32>,
        /// Risk-free rate in percent (default 6.5 India, 4.0 US)
        #[arg(long)]
        rate: Option<f64>,
        /// Dividend yield in percent
        #[arg(long, default_value_t = 0.0)]
        div_yield: f64,
        /// Volatility in percent for the probability of profit (default: ATM IV)
        #[arg(long)]
        iv: Option<f64>,
        /// Also chart today's P/L (Black-Scholes at each leg's IV)
        #[arg(long)]
        today: bool,
        /// Print JSON instead of a chart
        #[arg(long)]
        json: bool,
    },
    /// Expected moves and strike ideas from realized volatility
    Moves {
        symbol: String,
        #[arg(short, long, default_value = "1mo", value_parser = PERIODS)]
        period: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum StrategyArg {
    /// Buy ATM call, sell call ATM+W
    BullCall,
    /// Buy ATM put, sell put ATM-W
    BearPut,
    /// Buy ATM call and put
    Straddle,
    /// Buy put ATM-W and call ATM+W
    Strangle,
    /// Short iron condor: credit between ATM±W, wings at ATM±2W
    IronCondor,
    /// Long call butterfly ATM-W / 2×ATM / ATM+W
    Butterfly,
    /// Underlying at spot plus a short call ATM+W
    CoveredCall,
}

impl From<StrategyArg> for payoff::Preset {
    fn from(s: StrategyArg) -> Self {
        match s {
            StrategyArg::BullCall => payoff::Preset::BullCall,
            StrategyArg::BearPut => payoff::Preset::BearPut,
            StrategyArg::Straddle => payoff::Preset::Straddle,
            StrategyArg::Strangle => payoff::Preset::Strangle,
            StrategyArg::IronCondor => payoff::Preset::IronCondor,
            StrategyArg::Butterfly => payoff::Preset::Butterfly,
            StrategyArg::CoveredCall => payoff::Preset::CoveredCall,
        }
    }
}

#[derive(Subcommand)]
enum MonitorCmd {
    /// Thresholds, the worker and recent signals
    #[command(alias = "show")]
    Status {
        #[command(flatten)]
        out: JsonOutput,
    },
    /// One pass over every holding now
    Run {
        /// Send new signals to the notification channels
        #[arg(long)]
        notify: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
}

#[derive(Subcommand)]
enum NotifyCmd {
    /// Show which channels are configured
    #[command(alias = "show")]
    Status,
    /// Send a test message to every configured channel
    Test,
}

#[derive(Args, Clone, Copy)]
struct OrderFlags {
    /// Place the order without the interactive confirmation
    #[arg(short, long)]
    yes: bool,
    /// Resolve and preview the order, but don't send it
    #[arg(long)]
    dry_run: bool,
    /// With --dry-run: print the preview and estimated charges as JSON or CSV
    #[command(flatten)]
    out: TableOutput,
}

impl From<OrderFlags> for commands::OrderOpts {
    fn from(f: OrderFlags) -> Self {
        Self {
            yes: f.yes,
            dry_run: f.dry_run,
            format: f.out.into(),
        }
    }
}

/// Order-type prices for `trade buy` / `trade sell`: none = MARKET,
/// `--limit` = LIMIT, `--trigger` = SL-M, both = SL.
#[derive(Args, Clone, Copy)]
struct PriceFlags {
    /// Limit price (a LIMIT order; with --trigger, an SL order)
    #[arg(long)]
    limit: Option<f64>,
    /// Stop-loss trigger price (an SL-M order; with --limit, an SL order)
    #[arg(long, alias = "stop")]
    trigger: Option<f64>,
}

#[derive(Subcommand)]
enum TradeCmd {
    /// How to connect your broker account
    Setup,
    /// Create the credentials file, or show whether it is configured
    Config {
        /// Move secrets from the file into the OS keyring now
        #[arg(long)]
        keyring: bool,
    },
    /// Log in and save today's session (Zerodha, Upstox, Fyers; paste a Dhan token)
    Login,
    /// Live holdings (also synced into `portfolio`)
    Holdings,
    /// Open intraday positions
    Positions,
    /// Today's order book
    Orders,
    /// BUY on NSE: market, or --limit / --trigger for LIMIT, SL, SL-M (asks for confirmation)
    Buy {
        symbol: String,
        /// Number of shares
        qty: u32,
        #[command(flatten)]
        prices: PriceFlags,
        #[command(flatten)]
        flags: OrderFlags,
    },
    /// SELL on NSE: market, or --limit / --trigger for LIMIT, SL, SL-M (asks for confirmation)
    Sell {
        symbol: String,
        /// Number of shares
        qty: u32,
        #[command(flatten)]
        prices: PriceFlags,
        #[command(flatten)]
        flags: OrderFlags,
    },
    /// Limit BUY on NSE (asks for confirmation)
    Limit {
        symbol: String,
        /// Number of shares
        qty: u32,
        /// Limit price
        price: f64,
        #[command(flatten)]
        flags: OrderFlags,
    },
    /// GTT (good-till-triggered) orders: buy, sell, list, cancel
    Gtt {
        #[command(subcommand)]
        action: GttCmd,
    },
    /// Read-only check of the broker integration against your account; prints a
    /// redacted report to paste into a GitHub issue (never places an order)
    Selftest {
        /// Hide prices and order values in the report
        #[arg(long)]
        redact_amounts: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Pull today's executed trades (and GTT status) into the portfolio: preview, then --apply
    Sync {
        /// Ignore fills before this date (YYYY-MM-DD); Dhan also fetches its trade history
        #[arg(long, value_name = "DATE")]
        since: Option<String>,
        /// Write the changes into the portfolio (default: preview only)
        #[arg(long)]
        apply: bool,
        /// Notify (Telegram/Slack/Discord/email) about GTT changes and synced orders
        #[arg(long)]
        notify: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
}

#[derive(Subcommand)]
enum GttCmd {
    /// GTT BUY: place a LIMIT buy once the trigger trades (asks for confirmation)
    Buy {
        symbol: String,
        /// Number of shares
        qty: u32,
        /// Price that activates the GTT
        #[arg(long)]
        trigger: f64,
        /// Limit price of the order placed when it triggers
        #[arg(long)]
        limit: f64,
        #[command(flatten)]
        flags: OrderFlags,
    },
    /// GTT SELL: a stop-loss below the market or a target above it (asks for confirmation)
    Sell {
        symbol: String,
        /// Number of shares
        qty: u32,
        /// Price that activates the GTT
        #[arg(long)]
        trigger: f64,
        /// Limit price of the order placed when it triggers
        #[arg(long)]
        limit: f64,
        #[command(flatten)]
        flags: OrderFlags,
    },
    /// Your GTT orders, with status changes since the last look
    #[command(alias = "show")]
    List {
        /// Notify (Telegram/Slack/Discord/email) about GTTs that triggered or were cancelled
        #[arg(long)]
        notify: bool,
        #[command(flatten)]
        out: JsonOutput,
    },
    /// Cancel a GTT by id (asks for confirmation)
    Cancel {
        /// GTT id from `trade gtt list`
        id: String,
        #[command(flatten)]
        flags: OrderFlags,
    },
}

/// `backtest SYMBOL` runs one stock; the subcommands run the other forms.
#[derive(Args)]
#[command(
    args_conflicts_with_subcommands = true,
    subcommand_negates_reqs = true,
    after_help = "Examples:\n  \
stockwise backtest INFY -s macd                       one stock, Indian costs, next-open fills\n  \
stockwise backtest TCS -s rsi -P oversold=25 --json   override a parameter, JSON output\n  \
stockwise backtest portfolio TCS INFY HDFCBANK -s sma --rebalance monthly\n  \
stockwise backtest walkforward RELIANCE -s rsi --train 1y --test 3mo\n  \
stockwise backtest cpcv RELIANCE -s rsi -p 10y        purged cross-validation, PBO\n  \
stockwise backtest --universe nifty50 -s sma          every member, and all together\n  \
stockwise backtest strategies                         built-in and your own strategies\n\n\
Strategy files, costs and fills: docs/backtesting.md"
)]
struct BacktestArgs {
    #[command(subcommand)]
    action: Option<BacktestCmd>,
    /// Ticker, e.g. INFY (India) or AAPL with -m us
    #[arg(required_unless_present = "universe")]
    symbol: Option<String>,
    /// Backtest every member of an NSE index instead of one symbol: each alone, then all
    /// together as an equal-weight portfolio
    #[arg(long, value_enum, ignore_case = true, conflicts_with = "symbol")]
    universe: Option<market::Universe>,
    #[arg(short, long, default_value = "2y", value_parser = PERIODS)]
    period: String,
    #[command(flatten)]
    flags: BacktestFlags,
}

#[derive(Subcommand)]
enum BacktestCmd {
    /// One strategy across several stocks sharing one pot of capital
    Portfolio {
        /// Tickers, e.g. TCS INFY HDFCBANK
        #[arg(required = true, num_args = 1..)]
        symbols: Vec<String>,
        /// Capital split: equal, inverse-vol, or one weight per symbol (0.5,0.3,0.2)
        #[arg(long, default_value = "equal", value_parser = backtest::engine::Weights::parse)]
        weights: backtest::engine::Weights,
        /// Bring every symbol back to its weight each month or quarter
        #[arg(long, value_enum, ignore_case = true, default_value = "none")]
        rebalance: RebalanceArg,
        #[arg(short, long, default_value = "2y", value_parser = PERIODS)]
        period: String,
        #[command(flatten)]
        flags: BacktestFlags,
    },
    /// Tune parameters on rolling train windows; report only the unseen test windows
    #[command(alias = "wf")]
    Walkforward {
        /// Ticker, e.g. RELIANCE
        symbol: String,
        /// Train window, in trading time: 6mo, 1y, 2y, 90d
        #[arg(long, default_value = "1y", value_parser = backtest::walkforward::Window::parse)]
        train: backtest::walkforward::Window,
        /// Test window after each train window: 1mo, 3mo, 6mo
        #[arg(long, default_value = "3mo", value_parser = backtest::walkforward::Window::parse)]
        test: backtest::walkforward::Window,
        #[arg(short, long, default_value = "5y", value_parser = PERIODS)]
        period: String,
        #[command(flatten)]
        flags: BacktestFlags,
    },
    /// Combinatorially purged cross-validation: out-of-sample Sharpe paths and the
    /// probability of backtest overfitting (PBO)
    Cpcv {
        /// Ticker, e.g. RELIANCE
        symbol: String,
        /// Contiguous groups the history is cut into
        #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u16).range(2..=50))]
        groups: u16,
        /// Groups tested in each split (the rest train)
        #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..=49))]
        test_groups: u16,
        /// Train bars dropped before each test group
        #[arg(long, value_name = "BARS", default_value_t = backtest::cpcv::DEFAULT_PURGE)]
        purge: usize,
        /// Train bars dropped after each test group [default: 1% of the bars]
        #[arg(long, value_name = "BARS")]
        embargo: Option<usize>,
        #[arg(short, long, default_value = "5y", value_parser = PERIODS)]
        period: String,
        #[command(flatten)]
        flags: BacktestFlags,
    },
    /// List built-in and your own strategies, or check strategy files for errors
    Strategies {
        /// Strategy files to check instead of listing everything
        files: Vec<String>,
        /// Print JSON instead of a list
        #[arg(long)]
        json: bool,
    },
}

/// Options shared by every form of `backtest`.
#[derive(Args, Clone)]
struct BacktestFlags {
    /// Strategy: rsi, macd, sma, bb, vwap, mr, a file in your strategies folder, file:PATH.toml,
    /// or wasm:PATH.wasm (a plugin; needs the wasm-plugins feature)
    #[arg(short, long, default_value = "rsi")]
    strategy: String,
    /// Set a strategy parameter, e.g. -P oversold=25 (repeatable)
    #[arg(
        short = 'P',
        long = "param",
        value_name = "NAME=VALUE",
        value_parser = backtest::rules::parse_param_override
    )]
    params: Vec<(String, f64)>,
    /// Trading costs; auto = India delivery for INR stocks, crypto/FX for coins and pairs, US otherwise
    #[arg(long, value_enum, ignore_case = true, default_value = "auto")]
    costs: CostsArg,
    /// Brokerage per order: 20 (flat), 0.03% or 20,0.03% (whichever is lower)
    #[arg(long, value_parser = backtest::costs::Brokerage::parse)]
    brokerage: Option<backtest::costs::Brokerage>,
    /// Slippage per fill, in basis points, 0-1000 [default: 5, or 0 with --costs none]
    #[arg(long, value_name = "BPS", value_parser = slippage_bps)]
    slippage_bps: Option<f64>,
    /// When a signal fills: the next bar's open, or the signal bar's close (look-ahead)
    #[arg(long, value_enum, ignore_case = true, default_value = "next-open")]
    fill: FillArg,
    /// Starting capital, in the stock's currency
    #[arg(long, default_value = "100000", value_parser = capital)]
    capital: f64,
    /// `--json` prints the whole result, `--csv` the trades
    #[command(flatten)]
    out: TableOutput,
    /// Then forward-test the strategy on paper as deployment NAME (`sim deploy`, `sim drift`)
    #[arg(long, value_name = "NAME")]
    deploy_paper: Option<String>,
    /// Yearly interest on idle cash, in percent (overrides the strategy's [cash] yield_pct)
    #[arg(long, value_name = "PCT", value_parser = cash_sweep_pct)]
    cash_sweep: Option<f64>,
    /// Enter only while this holds: "CONDITION", "SYMBOL: CONDITION" or "[SYMBOL] weekly:
    /// CONDITION", e.g. "^NSEI: close > sma(200)" (repeatable; all must hold)
    #[arg(long, value_name = "FILTER", value_parser = backtest::rules::RegimeFilter::parse_cli)]
    regime: Vec<backtest::rules::RegimeFilter>,
    /// Add bootstrap bands (P05/P50/P95, fixed seed) of final equity, CAGR and drawdown
    #[arg(long)]
    monte_carlo: bool,
}

impl From<BacktestFlags> for commands::BacktestOpts {
    fn from(f: BacktestFlags) -> Self {
        use backtest::costs::CostPreset;
        Self {
            strategy: f.strategy,
            params: f.params,
            costs: match f.costs {
                CostsArg::Auto => CostPreset::Auto,
                CostsArg::None => CostPreset::None,
                CostsArg::InDelivery => CostPreset::InDelivery,
                CostsArg::InIntraday => CostPreset::InIntraday,
                CostsArg::Us => CostPreset::Us,
                CostsArg::Crypto => CostPreset::Crypto,
                CostsArg::Fx => CostPreset::Fx,
            },
            brokerage: f.brokerage,
            slippage_bps: f.slippage_bps,
            fill: match f.fill {
                FillArg::NextOpen => backtest::engine::Fill::NextOpen,
                FillArg::Close => backtest::engine::Fill::Close,
            },
            capital: f.capital,
            fmt: f.out.into(),
            deploy_paper: f.deploy_paper,
            cash_sweep_pct: f.cash_sweep,
            regime: f.regime,
            monte_carlo: f.monte_carlo,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum CostsArg {
    /// India delivery for INR stocks, US for the rest
    Auto,
    /// No costs or slippage
    None,
    /// NSE delivery: brokerage, STT 0.1% both sides, stamp duty, DP charge
    #[value(alias = "delivery")]
    InDelivery,
    /// NSE intraday: brokerage, STT 0.025% on sells, stamp duty
    #[value(alias = "intraday")]
    InIntraday,
    /// US: commission-free, slippage only
    Us,
    /// Crypto exchanges: 0.1% fee per order, 10 bps slippage
    Crypto,
    /// Spot FX: 2 bps slippage for the spread
    Fx,
}

#[derive(Clone, Copy, ValueEnum)]
enum FillArg {
    /// Next bar's open (no look-ahead)
    NextOpen,
    /// Signal bar's close (how StockWise 0.3 and earlier filled)
    Close,
}

#[derive(Clone, Copy, ValueEnum)]
enum RebalanceArg {
    None,
    Monthly,
    Quarterly,
}

impl From<RebalanceArg> for backtest::engine::Rebalance {
    fn from(r: RebalanceArg) -> Self {
        match r {
            RebalanceArg::None => Self::None,
            RebalanceArg::Monthly => Self::Monthly,
            RebalanceArg::Quarterly => Self::Quarterly,
        }
    }
}

fn capital(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if v > 0.0 && v <= 1e12 => Ok(v),
        _ => Err(format!("`{s}` must be a number above 0 and at most 1e12")),
    }
}

fn cash_sweep_pct(s: &str) -> Result<f64, String> {
    match s.trim().trim_end_matches('%').parse::<f64>() {
        Ok(v) if (0.0..100.0).contains(&v) => Ok(v),
        _ => Err(format!(
            "`{s}` must be a yearly rate from 0 to below 100, e.g. 6.5"
        )),
    }
}

fn slippage_bps(s: &str) -> Result<f64, String> {
    match s.parse::<f64>() {
        Ok(v) if (0.0..=1000.0).contains(&v) => Ok(v),
        _ => Err(format!(
            "`{s}` must be from 0 to 1000 basis points (1000 = 10%)"
        )),
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum DaemonMode {
    /// Paper-trading loop during market hours (IST; ET with `-m us`)
    Intraday,
    /// Daily post-market long-term scan
    Longterm,
}

#[derive(Clone, Copy, ValueEnum)]
enum ExportWhat {
    Portfolio,
    Watchlist,
}

#[derive(Clone, Copy, ValueEnum)]
enum ImportSource {
    /// Zerodha Kite holdings CSV
    #[value(alias = "zerodha")]
    Kite,
    /// INDmoney holdings CSV
    Indmoney,
    /// Groww stocks holdings export, saved as CSV
    Groww,
    /// Upstox holdings export (CSV)
    Upstox,
    /// CAMS / KFintech consolidated account statement (casparser JSON or CSV)
    #[value(alias = "cams", alias = "kfintech")]
    Cas,
    /// Any CSV with symbol, quantity and average-price columns
    Csv,
    /// RSU/ESPP stock-plan export (E*TRADE, Schwab, Fidelity, Shareworks, generic); needs --format
    EquityComp,
}

#[derive(Clone, Copy, ValueEnum)]
enum TaxCountry {
    /// India (STCG/LTCG)
    #[value(alias = "india")]
    In,
    /// United States
    #[value(alias = "usa")]
    Us,
    /// United Kingdom (Section 104 holding, same-day and 30-day rules)
    Uk,
    /// Canada (adjusted cost base, superficial loss rule)
    #[value(alias = "canada")]
    Ca,
}

#[derive(Clone, Copy, ValueEnum)]
enum AlertWhen {
    #[value(alias = ">")]
    Above,
    #[value(alias = "<")]
    Below,
    RsiBelow,
    RsiAbove,
    CrossAboveSma,
    CrossBelowSma,
    CrossAboveEma,
    CrossBelowEma,
    BreakoutHigh,
    BreakdownLow,
    ChangeAbove,
    ChangeBelow,
    VolumeSpike,
    ResultsIn,
}

/// A 3-letter currency code such as `usd` or `INR`, upper-cased.
fn parse_currency_code(value: &str) -> Result<String, String> {
    let code = value.trim().to_ascii_uppercase();
    if code.len() == 3 && code.chars().all(|c| c.is_ascii_alphabetic()) {
        Ok(code)
    } else {
        Err(format!(
            "`{value}` is not a 3-letter currency code (e.g. usd, inr)"
        ))
    }
}

/// The CLI spelling of a ValueEnum variant (e.g. `CostsArg::InDelivery` → "in-delivery"),
/// which is what the command handlers match on.
fn value_name<T: ValueEnum>(v: T) -> String {
    v.to_possible_value()
        .expect("no skipped variants")
        .get_name()
        .to_string()
}

/// Top-level help groups. Every subcommand must appear exactly once (tested).
const GROUPS: &[(&str, &[&str])] = &[
    (
        "Start here",
        &[
            "quote",
            "deep",
            "markets",
            "dashboard",
            "today",
            "hot",
            "search",
            "doctor",
            "cache",
            "worker",
            "tasks",
            "init",
            "use",
        ],
    ),
    (
        "Analysis",
        &[
            "analyze",
            "events",
            "insights",
            "verdict",
            "fundamental",
            "technical",
            "history",
            "chart",
            "compare",
            "risk",
            "correlate",
            "timeframes",
            "returns",
            "patterns",
            "support",
            "fibs",
            "volume",
            "gaps",
            "stoploss",
            "forecast",
        ],
    ),
    (
        "Market",
        &[
            "movers",
            "sectors",
            "heatmap",
            "sentiment",
            "conditions",
            "news",
            "rotation",
            "sectorcmp",
            "peers",
            "insider",
            "ipo",
            "earnings",
            "surprise",
            "matrix",
            "picks",
            "screen",
            "dividends",
            "results",
        ],
    ),
    ("Funds & F&O", &["mf", "options"]),
    ("Commodities & bonds", &["commodity", "bonds"]),
    (
        "Strategies & bots",
        &[
            "backtest", "sip", "whatif", "intraday", "longterm", "daemon", "sim", "report",
        ],
    ),
    (
        "Portfolio",
        &[
            "portfolio",
            "watch",
            "alert",
            "monitor",
            "digest",
            "calendar",
            "export",
            "import",
            "wealth",
            "networth",
            "equity-comp",
            "rebalance",
            "harvest",
            "tax",
            "divcal",
            "income",
            "pcorr",
        ],
    ),
    ("Planning", &["goal", "continuity"]),
    ("AI assistants", &["ask", "mcp", "connect", "undo"]),
    ("Interfaces", &["tui", "serve", "statusbar"]),
    ("Live trading", &["trade"]),
    (
        "Setup",
        &[
            "profile",
            "notify",
            "telegram",
            "config",
            "backup",
            "update",
            "feedback",
            "completions",
            "man",
            "help",
        ],
    ),
];

/// The short `stockwise --help`: the commands most people need, including
/// the 0.9 workflows (`today`, `hot`, `portfolio review`, `picks review`,
/// `tax reconcile`). `--help-all` shows every command (`GROUPS`). Entries
/// with a space name a subcommand. Titles reuse `GROUPS` titles, so they are
/// translated.
const CORE_GROUPS: &[(&str, &[&str])] = &[
    (
        "Start here",
        &[
            "init", "quote", "deep", "today", "hot", "markets", "search", "doctor",
        ],
    ),
    (
        "Portfolio",
        &[
            "portfolio",
            "portfolio review",
            "watch",
            "alert",
            "rebalance",
            "tax",
            "tax reconcile",
        ],
    ),
    ("Market", &["picks", "picks review", "screen", "news"]),
    ("Analysis", &["verdict", "analyze", "backtest"]),
    ("AI assistants", &["ask", "connect", "mcp"]),
    ("Interfaces", &["tui", "serve"]),
];

/// A command's one-line description by path (`portfolio review`).
fn command_about(cmd: &clap::Command, path: &str) -> Option<String> {
    let mut c = cmd;
    for part in path.split_whitespace() {
        c = c.find_subcommand(part)?;
    }
    c.get_about().map(|a| a.to_string())
}

/// The catalog entry for a help group title. Titles without one (e.g. a
/// newly added group) show in English.
fn group_msg(english: &str) -> Option<i18n::Msg> {
    use i18n::Msg;
    Some(match english {
        "Start here" => Msg::GroupStartHere,
        "Analysis" => Msg::GroupAnalysis,
        "Market" => Msg::GroupMarket,
        "Strategies & bots" => Msg::GroupStrategies,
        "Funds & F&O" => Msg::GroupFunds,
        "Commodities & bonds" => Msg::GroupCommoditiesBonds,
        "Portfolio" => Msg::GroupPortfolio,
        "Interfaces" => Msg::GroupInterfaces,
        "Live trading" => Msg::GroupLiveTrading,
        "Setup" => Msg::GroupSetup,
        "Planning" => Msg::GroupPlanning,
        "AI assistants" => Msg::GroupAi,
        _ => return None,
    })
}

/// A help group title in the active language.
fn group_title(english: &str) -> &str {
    match group_msg(english) {
        Some(msg) => i18n::t(msg),
        None => english,
    }
}

/// Translated one-line descriptions for the most-used commands; the rest
/// show their English doc comment.
fn localized_about(name: &str) -> Option<&'static str> {
    use i18n::Msg;
    if i18n::lang() == i18n::Lang::En {
        return None;
    }
    let msg = match name {
        "quote" => Msg::AboutQuote,
        "deep" => Msg::AboutDeep,
        "markets" => Msg::AboutMarkets,
        "dashboard" => Msg::AboutDashboard,
        "search" => Msg::AboutSearch,
        "doctor" => Msg::AboutDoctor,
        "portfolio" => Msg::AboutPortfolio,
        "watch" => Msg::AboutWatch,
        "alert" => Msg::AboutAlert,
        "completions" => Msg::AboutCompletions,
        "help" => Msg::HelpPrintHelp,
        _ => return None,
    };
    Some(i18n::t(msg))
}

/// Top-level help with commands grouped by purpose (clap would otherwise list
/// 60 commands flat). Descriptions come from the doc comments above.
/// `all` lists every command; otherwise only the core ones, with a pointer
/// to `--help-all`.
fn grouped_help_template(cmd: &clap::Command, all: bool) -> String {
    use colored::Colorize;
    let mut out = format!(
        "{{before-help}}{{about-with-newline}}\n{} {{usage}}\n",
        i18n::t(i18n::Msg::HelpUsage).bold().underline()
    );
    let groups = if all { GROUPS } else { CORE_GROUPS };
    let width = groups
        .iter()
        .flat_map(|(_, names)| names.iter())
        .map(|n| n.len())
        .max()
        .unwrap_or(12)
        .max(12);
    for (group, names) in groups {
        out.push_str(&format!(
            "\n{}\n",
            format!("{}:", group_title(group)).bold().underline()
        ));
        for name in *names {
            let about = localized_about(name)
                .map(str::to_string)
                .or_else(|| command_about(cmd, name))
                .unwrap_or_else(|| i18n::t(i18n::Msg::HelpPrintHelp).into());
            // Pad before styling so ANSI codes don't break the alignment.
            out.push_str(&format!(
                "  {} {}\n",
                format!("{:<width$}", name).bold(),
                about
            ));
        }
    }
    if !all {
        let total = cmd.get_subcommands().filter(|c| !c.is_hide_set()).count();
        out.push_str(&format!(
            "\n  {}\n",
            format!(
                "Showing the core commands. Run `stockwise --help-all` for all {total}, \
                 or `stockwise <command> --help` for one."
            )
            .dimmed()
        ));
    }
    out.push_str(&format!(
        "\n{}\n{{options}}{{after-help}}",
        i18n::t(i18n::Msg::HelpOptions).bold().underline()
    ));
    out
}

fn build_cli() -> clap::Command {
    build_cli_with(false)
}

/// The CLI with the short (core) or full (`--help-all`) top-level help.
fn build_cli_with(all: bool) -> clap::Command {
    let cmd = Cli::command();
    let template = grouped_help_template(&cmd, all);
    cmd.help_template(template)
}

/// Curated quick-start overview printed when `stockwise` is run with no arguments.
fn curated_quickstart_help(new_user: bool) -> String {
    use colored::Colorize;
    let mut out = String::new();
    out.push_str(&format!(
        "\n  {} — {}\n",
        "StockWise".bold().cyan(),
        "Terminal Stock Research, Portfolio, F&O & Tax Workbench".dimmed()
    ));
    out.push_str(&format!("  {}\n\n", "─".repeat(66).dimmed()));
    if new_user {
        out.push_str(&format!(
            "  {} Run {} to pick a market and import your holdings.\n\n",
            "New here?".bold().green(),
            "stockwise init".cyan().bold()
        ));
    }
    out.push_str(&format!(
        "  {}  {}\n",
        "Quick Lookup:".bold().yellow(),
        "stockwise <SYMBOL>  (e.g. `stockwise RELIANCE` or `stockwise AAPL -m us`)"
    ));

    let default_sections: &[(&str, &[(&str, &str)])] = &[
        (
            "Stock Research & Scores",
            &[
                (
                    "quote <SYM>",
                    "Live price, 52W range, valuation & circuit limits",
                ),
                (
                    "verdict <SYM>",
                    "6-pillar score (0–100) with data coverage; not a recommendation",
                ),
                (
                    "insights <SYM>",
                    "9-dimension fundamental cards & shareholding split",
                ),
                (
                    "score <SYM>",
                    "Piotroski 9-Point F-Score & Altman Z-Score breakdown",
                ),
                (
                    "events <SYM>",
                    "Corporate filings, dividends, splits & price reaction",
                ),
                (
                    "deep <SYM>",
                    "All-in-one deep dive (fundamentals + technicals + verdict)",
                ),
            ],
        ),
        (
            "Markets, F&O & IPOs",
            &[
                (
                    "markets",
                    "Global, US & Indian indices (--global, --crypto, --fx)",
                ),
                (
                    "options oi <SYM>",
                    "Option chain OI walls, PCR, Max Pain & LB/SC/SB/LU build-up",
                ),
                (
                    "ipo",
                    "Indian Mainboard & SME IPO board, subscription, GMP & demand scores",
                ),
                (
                    "screen <TYPE>",
                    "Screen by undervalued, growth, dividend, momentum, bluechip",
                ),
            ],
        ),
        (
            "Portfolio, Rebalancing & Tax",
            &[
                (
                    "portfolio",
                    "Live holdings, FIFO lots, XIRR & multi-currency valuation",
                ),
                (
                    "import <BROKER>",
                    "Import CSV/.xlsx from Zerodha, Groww, Upstox, Angel, CAS",
                ),
                (
                    "rebalance",
                    "Target allocation drift & inflow-only (--inflow) rebalance",
                ),
                (
                    "tax [in|us|uk]",
                    "Capital gains estimate, `tax export` & `tax advance` (234C)",
                ),
                (
                    "harvest",
                    "Lot-level tax-loss & ₹1.25L LTCG exemption harvesting",
                ),
            ],
        ),
        (
            "Interactive & AI Surfaces",
            &[
                (
                    "tui",
                    "Full-screen terminal workstation (Watchlist, Portfolio, Charts)",
                ),
                (
                    "serve --open",
                    "Local Web UI research & portfolio workbench",
                ),
                (
                    "ask \"<QUERY>\"",
                    "Ask an AI agent grounded in live StockWise tools",
                ),
                (
                    "mcp",
                    "Model Context Protocol server for Claude / Cursor / IDEs",
                ),
            ],
        ),
    ];

    let passive_sections: &[(&str, &[(&str, &str)])] = &[
        (
            "Portfolio, SIP Goals & Direct Mutual Funds",
            &[
                (
                    "portfolio",
                    "Live holdings, FIFO lots, XIRR & multi-currency valuation",
                ),
                (
                    "goal sip --target <AMT>",
                    "Goal-matched SIP planning with inflation & outcome bands",
                ),
                (
                    "mf search <QUERY>",
                    "AMFI NAVs, Direct vs Regular expense bleed & category screens",
                ),
                (
                    "rebalance",
                    "Target allocation drift & inflow-only (--inflow) rebalance",
                ),
                (
                    "tax [in|us|uk]",
                    "Capital gains estimate, `tax export` & `tax advance` (234C)",
                ),
                (
                    "harvest",
                    "Lot-level tax-loss & ₹1.25L LTCG exemption harvesting",
                ),
            ],
        ),
        (
            "Stock Research & Scores",
            &[
                (
                    "quote <SYM>",
                    "Live price, 52W range, valuation & circuit limits",
                ),
                (
                    "verdict <SYM>",
                    "6-pillar score (0–100) with data coverage; not a recommendation",
                ),
                (
                    "insights <SYM>",
                    "9-dimension fundamental cards & shareholding split",
                ),
                (
                    "score <SYM>",
                    "Piotroski 9-Point F-Score & Altman Z-Score breakdown",
                ),
                (
                    "events <SYM>",
                    "Corporate filings, dividends, splits & price reaction",
                ),
                (
                    "deep <SYM>",
                    "All-in-one deep dive (fundamentals + technicals + verdict)",
                ),
            ],
        ),
        (
            "Markets & Screening",
            &[
                (
                    "markets",
                    "Global, US & Indian indices (--global, --crypto, --fx)",
                ),
                (
                    "screen <TYPE>",
                    "Screen by undervalued, growth, dividend, bluechip",
                ),
                (
                    "ipo",
                    "Indian Mainboard & SME IPO board, subscription, GMP & demand scores",
                ),
            ],
        ),
        (
            "Interactive & AI Surfaces",
            &[
                (
                    "tui",
                    "Full-screen terminal workstation (Watchlist, Portfolio, Charts)",
                ),
                (
                    "serve --open",
                    "Local Web UI research & portfolio workbench",
                ),
                (
                    "ask \"<QUERY>\"",
                    "Ask an AI agent grounded in live StockWise tools",
                ),
                (
                    "mcp",
                    "Model Context Protocol server for Claude / Cursor / IDEs",
                ),
            ],
        ),
    ];

    let sections = if config::effective_profile().mode == config::ProfileMode::Passive {
        passive_sections
    } else {
        default_sections
    };

    for (title, rows) in sections {
        out.push_str(&format!("\n  {}\n", title.bold().underline()));
        for (cmd, desc) in *rows {
            out.push_str(&format!("    {:<20} {}\n", cmd.cyan().bold(), desc));
        }
    }
    out.push_str(&format!(
        "\n  {}\n",
        "Run `stockwise --help` for the core commands, `stockwise --help-all` for every command, or `stockwise doctor` to check setup."
            .dimmed()
    ));
    out
}

/// The market for this run and where it came from: `-m` (`flag`), else
/// `STOCKWISE_MARKET`, else the market bound to `portfolio` when it was
/// picked for this run, else the config file (`stockwise use`), else the
/// binding of `portfolio` when it is the config file's, else India. A
/// portfolio picked for this run without a binding never borrows the config
/// file portfolio's binding. See
/// [`config::pick_market`].
fn run_market(
    flag: Option<Market>,
    portfolio: Option<&str>,
    portfolio_explicit: bool,
) -> (Market, config::Source) {
    let cfg = config::get();
    let env = std::env::var("STOCKWISE_MARKET").ok();
    let name = portfolio::normalize_name(portfolio).ok().flatten();
    let bound = cfg.portfolio_market(name.as_deref());
    config::pick_market(
        flag.map(Market::code),
        env.as_deref(),
        bound,
        portfolio_explicit,
        cfg.market.as_deref(),
    )
    .and_then(|(v, src)| Market::from_str(&v, true).ok().map(|m| (m, src)))
    .unwrap_or((Market::In, config::Source::Default))
}

/// The tickers given to the chosen command, at any depth (`quote AAPL`,
/// `options chain NIFTY`), each with its slot in argv when one is found.
/// Empty for commands without a `symbol` or `symbols` argument.
fn command_symbols(matches: &clap::ArgMatches, args: &[String]) -> Vec<(String, Option<usize>)> {
    let mut level = matches;
    let mut vals: Vec<String> = Vec::new();
    let mut cmd = Cli::command();
    let mut long: Option<String> = None;
    while let Some((name, sub)) = level.subcommand() {
        let Some(sc) = cmd.find_subcommand(name).cloned() else {
            break;
        };
        for id in ["symbols", "symbol"] {
            if let Ok(Some(v)) = sub.try_get_many::<String>(id) {
                vals = v.cloned().collect();
                long = sc
                    .get_arguments()
                    .find(|a| a.get_id() == id)
                    .and_then(|a| a.get_long())
                    .map(str::to_string);
                break;
            }
        }
        cmd = sc;
        level = sub;
    }
    // An option-backed list (`--symbols A,B` / `--symbols=A,B`): the slots
    // of its values, each of which may hold several delimited symbols.
    if let Some(long) = long {
        let flag = format!("--{long}");
        let attached = format!("--{long}=");
        let mut opt_slots = Vec::new();
        let mut i = 1;
        while i < args.len() {
            if args[i].starts_with(&attached) {
                opt_slots.push(i);
            } else if args[i] == flag {
                while i + 1 < args.len() && !args[i + 1].starts_with('-') {
                    i += 1;
                    opt_slots.push(i);
                }
            }
            i += 1;
        }
        // Each comma-separated piece pairs with one symbol, so a repeated
        // symbol (`--symbols A A`) gets its own slot.
        let mut pieces: Vec<(usize, String, bool)> = opt_slots
            .iter()
            .flat_map(|&i| {
                let value = args[i].strip_prefix(&attached).unwrap_or(&args[i]);
                value
                    .split(',')
                    .map(move |p| (i, p.to_string(), false))
                    .collect::<Vec<_>>()
            })
            .collect();
        return vals
            .into_iter()
            .map(|v| {
                let at = pieces
                    .iter_mut()
                    .find(|(_, p, used)| !*used && *p == v)
                    .map(|(i, _, used)| {
                        *used = true;
                        *i
                    });
                (v, at)
            })
            .collect();
    }
    // Pair each symbol with the next positional slot of the leaf command
    // that holds the same text.
    let slots = leaf_positional_slots(args);
    let mut next = 0;
    vals.into_iter()
        .map(|v| {
            let at = slots[next.min(slots.len())..]
                .iter()
                .position(|&i| args[i] == v)
                .map(|k| next + k);
            if let Some(k) = at {
                next = k + 1;
            }
            (v, at.map(|k| slots[k]))
        })
        .collect()
}

/// `token` with the symbol `typed` replaced by `new`: the whole token, or
/// one comma-separated piece of an option value (`--symbols=A,B`, `A,B`).
/// `None` when the token does not hold `typed`.
fn replace_symbol(token: &str, typed: &str, new: &str) -> Option<String> {
    if token == typed {
        return Some(new.to_string());
    }
    let (prefix, rest) = match token.split_once('=') {
        Some((p, r)) if token.starts_with("--") => (format!("{p}="), r),
        _ => (String::new(), token),
    };
    let mut hit = false;
    let pieces: Vec<&str> = rest
        .split(',')
        .map(|p| {
            if p == typed {
                hit = true;
                new
            } else {
                p
            }
        })
        .collect();
    hit.then(|| format!("{prefix}{}", pieces.join(",")))
}

/// The argv slots that hold positional values of the innermost command,
/// read from the raw arguments the way clap reads them: option values
/// (`--portfolio isa`, `-s FILE`), attached ones (`--portfolio=isa`, `-sFILE`)
/// and subcommand names are skipped, and `--` ends the options.
fn leaf_positional_slots(args: &[String]) -> Vec<usize> {
    let mut chain = vec![Cli::command()];
    let mut slots = Vec::new();
    // Whether an argument (of this command or an ancestor: globals) takes a value.
    let takes_value = |chain: &[clap::Command], pick: &dyn Fn(&clap::Arg) -> bool| {
        chain
            .iter()
            .rev()
            .flat_map(|c| c.get_arguments())
            .find(|a| pick(a))
            .is_some_and(|a| a.get_action().takes_values())
    };
    let mut i = 1;
    let mut only_positional = false;
    while i < args.len() {
        let a = args[i].as_str();
        if only_positional {
            slots.push(i);
        } else if a == "--" {
            only_positional = true;
        } else if let Some(long) = a.strip_prefix("--") {
            if !long.contains('=')
                && takes_value(&chain, &|arg: &clap::Arg| {
                    arg.get_long() == Some(long)
                        || arg.get_all_aliases().is_some_and(|al| al.contains(&long))
                })
            {
                i += 1; // the value is the next slot
            }
        } else if let Some(short) = a.strip_prefix('-').filter(|s| !s.is_empty()) {
            // `-s FILE` takes the next slot; `-sFILE` and `-abc` do not.
            let mut chars = short.chars();
            if let (Some(c), None) = (chars.next(), chars.next())
                && takes_value(&chain, &|arg: &clap::Arg| arg.get_short() == Some(c))
            {
                i += 1;
            }
        } else if let Some(sc) = chain
            .last()
            .and_then(|c| c.find_subcommand(a))
            .cloned()
            .filter(|_| slots.is_empty())
        {
            chain.push(sc);
        } else {
            slots.push(i);
        }
        i += 1;
    }
    slots
}

/// Detect whether raw CLI arguments represent a bare symbol invocation such as
/// `stockwise RELIANCE`, `stockwise AAPL -m us`, or `stockwise NIFTY --json`.
fn parse_bare_symbol_invocation(
    args: &[String],
    default_market: Market,
) -> Option<(String, Market, Format)> {
    if args.len() < 2 {
        return None;
    }
    let cmd = Cli::command();
    let mut market = default_market;
    let mut fmt = Format::Table;
    let mut symbol: Option<String> = None;
    // `-m`/`--market` given on the command line (not just a default market).
    let mut market_flag = false;

    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-m" || a == "--market" {
            let val = args.get(i + 1)?;
            market = Market::from_str(val, true).ok()?;
            market_flag = true;
            i += 2;
        } else if let Some(val) = a.strip_prefix("--market=") {
            market = Market::from_str(val, true).ok()?;
            market_flag = true;
            i += 1;
        } else if a == "--portfolio" {
            portfolio_name(args.get(i + 1)?).ok()?;
            i += 2;
        } else if let Some(val) = a.strip_prefix("--portfolio=") {
            portfolio_name(val).ok()?;
            i += 1;
        } else if a == "--profile" {
            let val = args.get(i + 1)?;
            let spec = config::parse_profile_spec(val).ok()?;
            config::set_cli_profile(Some(spec), config::Source::Flag);
            i += 2;
        } else if let Some(val) = a.strip_prefix("--profile=") {
            let spec = config::parse_profile_spec(val).ok()?;
            config::set_cli_profile(Some(spec), config::Source::Flag);
            i += 1;
        } else if a == "--json" {
            if fmt == Format::Csv {
                return None;
            }
            fmt = Format::Json;
            i += 1;
        } else if a == "--csv" {
            if fmt == Format::Json {
                return None;
            }
            fmt = Format::Csv;
            i += 1;
        } else if a == "-v" || a == "--verbose" {
            i += 1;
        } else if a.starts_with('-') {
            return None;
        } else if symbol.is_none() {
            symbol = Some(a.to_string());
            i += 1;
        } else {
            // More than one positional token — let clap handle subcommands/errors.
            return None;
        }
    }

    let sym = symbol?;
    // A word that is exactly a command or alias is that command: clap already
    // took it, so only a mistake can leave it here. A word that matches one
    // only in a different case is a ticker when it is all capitals and either
    // one letter (`C`, `T`, `A`: a ticker, since the lowercase letter is the
    // alias) or an explicit `-m` says it is one (`stockwise ALL -m us`).
    // Anything else (`Quote`, `QUOTE`, `growht`) stays a clap error, which
    // suggests the command. `stockwise quote C` always works.
    let upper = sym.to_ascii_uppercase();
    let capitals = sym == upper && sym.chars().any(|c| c.is_ascii_alphabetic());
    let ticker_wins = capitals && (sym.len() == 1 || market_flag);
    for sc in cmd.get_subcommands() {
        let names = std::iter::once(sc.get_name()).chain(sc.get_all_aliases());
        for name in names {
            if name == sym || (name.eq_ignore_ascii_case(&sym) && !ticker_wins) {
                return None;
            }
        }
    }
    // Accept if the user typed an uppercase/numeric/suffixed ticker (e.g. RELIANCE, TCS.NS, ^NSEI, 500325)
    // OR if it resolves to a known index alias / colloquial alias / directory ticker.
    let valid_chars = sym.len() <= 20
        && sym
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '^' | '&' | '=' | ':'));
    if !valid_chars {
        return None;
    }
    let is_known_alias = market::resolve_index_alias(&upper, market).is_some()
        || market::normalize_india_ticker(&upper) != upper
        || market::SYMBOL_DIRECTORY.iter().any(|(s, _)| {
            s.eq_ignore_ascii_case(&sym)
                || s.split('.')
                    .next()
                    .is_some_and(|b| b.eq_ignore_ascii_case(&sym))
        });
    let typed_like_ticker = sym == upper
        && sym
            .chars()
            .any(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && (sym.len() >= 2 || sym.chars().all(|c| c.is_ascii_uppercase()));

    if is_known_alias || typed_like_ticker {
        Some((sym, market, fmt))
    } else {
        None
    }
}

/// Commands that take `-p/--period`, with their current default period.
fn period_defaults(cmd: &clap::Command) -> Vec<(String, String)> {
    cmd.get_subcommands()
        .filter_map(|sc| {
            let arg = sc.get_arguments().find(|a| a.get_id() == "period")?;
            let default = arg
                .get_default_values()
                .first()
                .map(|v| v.to_string_lossy().into_owned())
                .unwrap_or_default();
            Some((sc.get_name().to_string(), default))
        })
        .collect()
}

/// Make the config file's values the clap defaults, so flags and env vars
/// still win and `--help` shows the effective default. `cfg` is validated.
fn with_config_defaults(mut cmd: clap::Command, cfg: &config::Config) -> clap::Command {
    if let Some(m) = cfg
        .market
        .as_deref()
        .and_then(|m| config::market_value(m).ok())
    {
        cmd = cmd.mut_arg("market", |a| a.default_value(m));
    }
    if cfg.ai == Some(true) {
        cmd = cmd.mut_arg("ai", |a| a.default_value("true"));
    }
    // clap defaults are 'static; these few strings live for the whole run.
    let leak = |s: &str| -> &'static str { Box::leak(s.trim().to_string().into_boxed_str()) };
    if let Some(q) = cfg.quote_currency.as_deref() {
        let q = leak(q);
        cmd = cmd.mut_arg("quote_currency", |a| a.default_value(q));
    }
    if let Some(p) = cfg.portfolio.as_deref() {
        let p = leak(p);
        cmd = cmd.mut_arg("portfolio", |a| a.default_value(p));
    }
    for (name, period) in &cfg.periods {
        if let Ok(p) = config::period_value(period) {
            cmd = cmd.mut_subcommand(name, |sc| sc.mut_arg("period", |a| a.default_value(p)));
        }
    }
    cmd
}

/// Where a global option's value came from.
fn arg_source(matches: &clap::ArgMatches, id: &str, in_file: bool) -> config::Source {
    match matches.value_source(id) {
        Some(ValueSource::CommandLine) => config::Source::Flag,
        Some(ValueSource::EnvVariable) => config::Source::Env,
        _ if in_file => config::Source::File,
        _ => config::Source::Default,
    }
}

/// `stockwise man`: roff rendered from the clap definition, so the pages always
/// match the binary. Release archives ship the `--dir` output under `man/`.
fn cmd_man(dir: Option<&std::path::Path>) -> anyhow::Result<()> {
    use anyhow::Context;
    let Some(dir) = dir else {
        let mut page = Vec::new();
        clap_mangen::Man::new(Cli::command()).render(&mut page)?;
        print!("{}", String::from_utf8_lossy(&page));
        return Ok(());
    };
    std::fs::create_dir_all(dir).with_context(|| format!("could not create {}", dir.display()))?;
    clap_mangen::generate_to(Cli::command(), dir)
        .with_context(|| format!("could not write man pages to {}", dir.display()))?;
    println!(
        "Wrote stockwise.1 and one page per command to {}",
        dir.display()
    );
    Ok(())
}

/// Exit quietly when stdout is closed early (`stockwise ... | head`) instead
/// of panicking with "failed printing to stdout: Broken pipe".
fn exit_quietly_on_broken_pipe() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if msg.contains("Broken pipe") {
            std::process::exit(0);
        }
        default_hook(info);
    }));
}

/// Whether the command line asks for JSON output (`--json`, or `--format json`
/// where a command has it), so errors come out as JSON too.
fn wants_json(args: &[String]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|a| *a != "--")
        .enumerate()
        .any(|(i, a)| {
            a == "--json"
                || a.eq_ignore_ascii_case("--format=json")
                || (a == "--format"
                    && args
                        .get(i + 2)
                        .is_some_and(|v| v.eq_ignore_ascii_case("json")))
        })
}

/// An error as `{"error":{"message":…,"exit_code":…}}`.
fn error_json(message: &str, exit_code: i32) -> String {
    serde_json::json!({ "error": { "message": message.trim(), "exit_code": exit_code } })
        .to_string()
}

/// Print an error and exit: JSON on stderr under `--json`, else the usual
/// red "Error:" line.
fn fail(args: &[String], message: &str, exit_code: i32) -> ! {
    if wants_json(args) {
        eprintln!("{}", error_json(message, exit_code));
    } else {
        eprintln!(
            "\n  {} {}\n",
            colored::Colorize::red(i18n::t(i18n::Msg::ErrorPrefix)),
            message
        );
    }
    std::process::exit(exit_code);
}

/// A clap error: JSON under `--json` (help and version still print as text).
fn clap_fail(args: &[String], e: clap::Error) -> ! {
    use clap::error::ErrorKind;
    let informational = matches!(
        e.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    if wants_json(args) && !informational {
        let text = e.render().to_string();
        let first = text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("invalid arguments")
            .trim_start_matches("error: ");
        eprintln!("{}", error_json(first, e.exit_code()));
        std::process::exit(e.exit_code());
    }
    e.exit()
}

/// Windows defaults the main thread to a 1 MiB stack (Linux/macOS use 8 MiB).
/// Building the full CLI tree and driving the command dispatch state machine
/// exceeds 1 MiB in unoptimized builds, so run on an explicit 8 MiB stack.
const MAIN_STACK_SIZE: usize = 8 * 1024 * 1024;

fn main() {
    std::thread::Builder::new()
        .name("stockwise-main".into())
        .stack_size(MAIN_STACK_SIZE)
        .spawn(|| {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .thread_stack_size(MAIN_STACK_SIZE)
                .enable_all()
                .build()
                .expect("failed to build tokio runtime");
            rt.block_on(Box::pin(async_main()));
        })
        .expect("failed to spawn main thread")
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e));
}

async fn async_main() {
    exit_quietly_on_broken_pipe();
    // Before parsing, so the bare-symbol path (`stockwise TCS -v`) logs too.
    netlog::init(
        std::env::args_os()
            .skip(1)
            .take_while(|a| a != "--")
            .any(|a| a == "--verbose" || a == "-v"),
    );
    // The language is needed before parsing: the help text is built from it.
    // args_os: a non-UTF-8 argument is clap's to report, not a panic here.
    let mut args: Vec<String> = std::env::args_os()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // The config file comes first: it can set the language too.
    let period_cmds: Vec<String> = period_defaults(&Cli::command())
        .into_iter()
        .map(|(c, _)| c)
        .collect();
    let period_refs: Vec<&str> = period_cmds.iter().map(String::as_str).collect();
    let cfg_state = config::install(config::load(&period_refs));
    let (lang, source) = i18n::detect_with_config(
        &args,
        |k| std::env::var(k).ok(),
        config::get().lang.as_deref(),
    );
    i18n::set_lang(lang, source);
    let mut cmd = with_config_defaults(build_cli(), config::get());
    if args.len() == 1 {
        let new_user = portfolio::Portfolio::load()
            .map(|p| p.holdings.is_empty())
            .unwrap_or(false);
        print!("{}", curated_quickstart_help(new_user));
        return;
    }
    if args.iter().any(|a| a == "--help-all") {
        let mut all = with_config_defaults(build_cli_with(true), config::get());
        let _ = all.print_long_help();
        println!();
        return;
    }
    let periods = period_defaults(&cmd);
    let matches = match cmd.try_get_matches_from_mut(&args) {
        Ok(m) => m,
        Err(e) => {
            // `--portfolio NAME` / `--portfolio=NAME`, else the env var.
            let flag_portfolio = args.iter().enumerate().find_map(|(i, a)| {
                a.strip_prefix("--portfolio=")
                    .map(str::to_string)
                    .or_else(|| {
                        (a == "--portfolio")
                            .then(|| args.get(i + 1).cloned())
                            .flatten()
                    })
            });
            let explicit_portfolio = flag_portfolio.clone().or_else(|| {
                std::env::var("STOCKWISE_PORTFOLIO")
                    .ok()
                    .filter(|p| !p.trim().is_empty())
            });
            let portfolio = explicit_portfolio
                .clone()
                .or_else(|| config::get().portfolio.clone());
            let (default_market, market_source) =
                run_market(None, portfolio.as_deref(), explicit_portfolio.is_some());
            if matches!(e.kind(), clap::error::ErrorKind::InvalidSubcommand)
                && let Some((sym, m, fmt)) = parse_bare_symbol_invocation(&args, default_market)
            {
                if let Err(e) = portfolio::select(portfolio.as_deref()) {
                    fail(&args, &format!("{e:#}"), 2);
                }
                let market_flag = args
                    .iter()
                    .any(|a| a == "-m" || a == "--market" || a.starts_with("--market="));
                let (sym, m) = if market_flag || market_source == config::Source::Env {
                    (sym, m)
                } else {
                    let r = crossmarket::resolve(&sym, m);
                    if let Some(h) = &r.hint {
                        eprintln!("  {}", colored::Colorize::dimmed(h.as_str()));
                    }
                    (r.symbol, r.market)
                };
                if let Err(err) = commands::cmd_smart_overview(&sym, m, fmt).await {
                    fail(&args, &format!("{err:#}"), 1);
                }
                return;
            }
            clap_fail(&args, e);
        }
    };
    let mut matches = matches;
    let mut cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| clap_fail(&args, e));

    // A broken config file stops everything except the commands that help fix it.
    if let config::Status::Invalid(msg) = &cfg_state.status
        && !matches!(
            cli.command,
            Commands::Profile { .. }
                | Commands::Config { .. }
                | Commands::Init { .. }
                | Commands::Use { .. }
                | Commands::Doctor { .. }
                | Commands::Backup { .. }
                | Commands::Update { .. }
                | Commands::Feedback { .. }
                | Commands::Completions { .. }
        )
    {
        fail(&args, msg, 1);
    }
    // `backup` runs with a broken config file (a restore can replace it), but
    // the file's `home` setting is unreadable then: insist on STOCKWISE_HOME
    // rather than fall back to the default data directory without a word.
    if let config::Status::Invalid(msg) = &cfg_state.status
        && matches!(cli.command, Commands::Backup { .. })
        && std::env::var_os("STOCKWISE_HOME").is_none_or(|v| v.is_empty())
    {
        eprintln!(
            "\n  {} {}\n  `backup` cannot read the config file's `home` setting while the file is \
             invalid. Fix it, or set STOCKWISE_HOME to your data directory.\n",
            colored::Colorize::red("Error:"),
            msg
        );
        std::process::exit(1);
    }

    let cfg = config::get();
    let profile_source = arg_source(&matches, "profile", cfg.profile.mode.is_some());
    config::set_cli_profile(cli.profile, profile_source);
    let sources = config::CliSources {
        market: arg_source(&matches, "market", cfg.market.is_some()),
        ai: if matches.value_source("no_ai") == Some(ValueSource::CommandLine) {
            config::Source::Flag
        } else {
            arg_source(&matches, "ai", cfg.ai.is_some())
        },
        quote_currency: arg_source(&matches, "quote_currency", cfg.quote_currency.is_some()),
        portfolio: arg_source(&matches, "portfolio", cfg.portfolio.is_some()),
    };
    let mut sources = sources;
    // -m > STOCKWISE_MARKET > portfolio binding > `stockwise use` / config.
    let (mut m, market_source) = run_market(
        (sources.market == config::Source::Flag).then_some(cli.market),
        cli.portfolio.as_deref(),
        matches!(
            sources.portfolio,
            config::Source::Flag | config::Source::Env
        ),
    );
    sources.market = market_source;
    // No -m: a symbol that names its market moves the command there.
    if !matches!(market_source, config::Source::Flag | config::Source::Env) {
        let found = command_symbols(&matches, &args);
        let symbols: Vec<String> = found.iter().map(|(s, _)| s.clone()).collect();
        if !symbols.is_empty() {
            let (picked, res) = crossmarket::resolve_all(&symbols, m);
            let mut rewrote = false;
            for ((typed, at), r) in found.iter().zip(&res) {
                if r.market == picked {
                    if let Some(h) = &r.hint {
                        eprintln!("  {}", colored::Colorize::dimmed(h.as_str()));
                    }
                    if r.symbol != *typed {
                        // Only the symbol's own argv slot: an option value
                        // with the same text stays as typed.
                        if let Some(a) = at.and_then(|i| args.get_mut(i))
                            && let Some(new) = replace_symbol(a, typed, &r.symbol)
                        {
                            *a = new;
                            rewrote = true;
                        }
                    }
                } else {
                    eprintln!(
                        "  {}",
                        colored::Colorize::dimmed(
                            format!(
                                "{} looks like a {} symbol; look it up with -m {}",
                                typed.to_ascii_uppercase(),
                                r.market.label(),
                                r.market.code()
                            )
                            .as_str()
                        )
                    );
                }
            }
            if rewrote {
                matches = with_config_defaults(build_cli(), config::get())
                    .try_get_matches_from(&args)
                    .unwrap_or_else(|e| clap_fail(&args, e));
                cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| clap_fail(&args, e));
            }
            m = picked;
        }
    }
    ai::set_auto_ai(cli.ai && !cli.no_ai);
    market::set_quote_currency(&cli.quote_currency);
    if let Err(e) = portfolio::select(cli.portfolio.as_deref()) {
        fail(&args, &format!("{e:#}"), 2);
    }

    let cli_profile = cli.profile;
    let result = Box::pin(dispatch(
        cli.command,
        m,
        sources,
        periods,
        profile_source,
        cli_profile,
    ))
    .await;

    if let Err(e) = result {
        fail(&args, &format!("{e:#}"), 1);
    }
}

async fn dispatch(
    command: Commands,
    m: Market,
    sources: config::CliSources,
    periods: Vec<(String, String)>,
    profile_source: config::Source,
    cli_profile: Option<config::ProfileSpec>,
) -> anyhow::Result<()> {
    match command {
        Commands::Quote { symbols, out } => commands::cmd_quote(&symbols, m, out.into()).await,
        Commands::Deep {
            symbol,
            period,
            out,
        } => commands::cmd_deep(&symbol, &period, m, out.json).await,
        Commands::Markets {
            out,
            crypto,
            fx,
            global,
        } => commands::cmd_markets(m, out.into(), crypto, fx, global).await,
        Commands::Dashboard => commands::cmd_dashboard(m).await,
        Commands::Search { query, out } => commands::cmd_search(&query, out.into()).await,
        Commands::Doctor { out } => commands::cmd_doctor(m, sources, out.json).await,
        Commands::Cache { action } => match action {
            CacheAction::Status => commands::cmd_cache(false),
            CacheAction::Clear { what } => commands::cmd_cache_clear(what).await,
            CacheAction::Warm { background } => commands::cmd_cache_warm(m, background).await,
            CacheAction::Snapshots {
                cap,
                sector,
                min_pe,
                max_pe,
                min_roe,
                min_div_yield,
                min_rvol,
                sort,
                asc,
                limit,
                json,
            } => commands::cmd_cache_snapshots(
                commands::SnapshotQuery {
                    market: (sources.market == config::Source::Flag).then_some(m),
                    cap: cap.map(Into::into),
                    sector,
                    min_pe,
                    max_pe,
                    min_roe,
                    min_div_yield,
                    min_rvol,
                    sort: Some(sort),
                    ascending: asc,
                    limit,
                },
                json,
            ),
        },
        Commands::Worker { action } => {
            let name = match action {
                WorkerAction::Install { dry_run, interval } => {
                    return commands::cmd_worker_install(m, dry_run, interval);
                }
                WorkerAction::Uninstall { dry_run } => {
                    return commands::cmd_worker_uninstall(dry_run);
                }
                WorkerAction::ServiceStatus => return commands::cmd_worker_service_status(),
                WorkerAction::Start => "start",
                WorkerAction::Stop => "stop",
                WorkerAction::Status => "status",
                WorkerAction::Run { once: false } => "run",
                WorkerAction::Run { once: true } => "once",
            };
            commands::cmd_worker(name, m).await
        }
        Commands::Tasks { action } => match action.unwrap_or(TasksAction::List {
            limit: 30,
            json: false,
        }) {
            TasksAction::List { limit, json } => commands::cmd_tasks_list(limit, json),
            TasksAction::Show { id, json } => commands::cmd_tasks_show(id, json),
            TasksAction::Cancel { id } => commands::cmd_tasks_cancel(id),
            TasksAction::Add { kind, args } => commands::cmd_tasks_add(kind, &args, m),
        },
        Commands::Init { imports, no_mcp } => {
            commands::cmd_init(
                m,
                sources.market == config::Source::Flag,
                (profile_source == config::Source::Flag)
                    .then_some(cli_profile)
                    .flatten(),
                &imports,
                no_mcp,
            )
            .await
        }

        Commands::Use {
            targets,
            bind,
            unbind,
            out,
        } => commands::cmd_use(&targets, bind, unbind, m, sources, out.json),
        Commands::Analyze { symbol, out } => commands::cmd_analyze(&symbol, m, out.json).await,
        Commands::Events {
            symbol,
            days,
            ai,
            out,
        } => commands::cmd_events(&symbol, days, ai, m, out.into()).await,
        Commands::Insights { symbol, out } => commands::cmd_insights(&symbol, m, out.json).await,
        Commands::Verdict {
            symbol,
            explain,
            horizon,
            out,
        } => commands::cmd_verdict(&symbol, m, out.json, explain, horizon.into()).await,
        Commands::Fundamental {
            action,
            symbol,
            json,
            explain,
        } => match action {
            Some(FundamentalCmd::Score {
                symbol,
                json: sub_json,
                explain: sub_explain,
            }) => {
                commands::cmd_fundamental_score(
                    &symbol,
                    m,
                    sub_json || json,
                    sub_explain || explain,
                )
                .await
            }
            None => {
                let Some(symbol) = symbol else {
                    anyhow::bail!("A symbol is required. Usage: `stockwise score <SYMBOL>`");
                };
                commands::cmd_fundamental_score(&symbol, m, json, explain).await
            }
        },
        Commands::Technical {
            symbol,
            period,
            explain,
            out,
        } => commands::cmd_technical(&symbol, &period, m, out.into(), explain).await,
        Commands::History {
            symbol,
            period,
            json,
            csv,
        } => commands::cmd_history(&symbol, &period, m, Format::from_flags(json, csv)).await,
        Commands::Chart { symbol } => commands::cmd_chart(&symbol, m).await,
        Commands::Compare { symbols, out } => commands::cmd_compare(&symbols, m, out.into()).await,
        Commands::Risk {
            symbol,
            period,
            out,
        } => commands::cmd_risk(&symbol, &period, m, out.into()).await,
        Commands::Correlate { symbols, out } => {
            commands::cmd_correlate(&symbols, m, out.into()).await
        }
        Commands::Timeframes { symbol } => commands::cmd_multitimeframe(&symbol, m).await,
        Commands::Returns { symbol, out } => commands::cmd_returns(&symbol, m, out.into()).await,
        Commands::Patterns { symbol, period } => commands::cmd_patterns(&symbol, &period, m).await,
        Commands::Support { symbol, period } => commands::cmd_support(&symbol, &period, m).await,
        Commands::Fibs { symbol, period } => commands::cmd_fibs(&symbol, &period, m).await,
        Commands::Volume { symbol, period } => commands::cmd_volume(&symbol, &period, m).await,
        Commands::Gaps { symbol, period } => commands::cmd_gaps(&symbol, &period, m).await,
        Commands::Stoploss {
            symbol,
            entry,
            capital,
            risk_pct,
            period,
        } => commands::cmd_stoploss(&symbol, entry, &period, capital, risk_pct, m).await,
        Commands::Forecast {
            symbol,
            days,
            period,
        } => commands::cmd_forecast(&symbol, days, &period, m).await,

        Commands::Movers { universe, cap, out } => {
            commands::cmd_movers(m, universe, cap, out.into()).await
        }
        Commands::Sectors { name, cap, out } => {
            commands::cmd_sectors(m, name, cap, out.into()).await
        }
        Commands::Heatmap { universe, cap } => commands::cmd_heatmap(m, universe, cap).await,
        Commands::Sentiment => commands::cmd_sentiment(m).await,
        Commands::Conditions { universe, out } => {
            commands::cmd_conditions(m, universe, out.json).await
        }
        Commands::News {
            symbol,
            days,
            limit,
            out: news_out,
        } => commands::cmd_news(&symbol, m, days, limit, news_out.json).await,
        Commands::Rotation => commands::cmd_rotation(m).await,
        Commands::Sectorcmp { sector1, sector2 } => {
            commands::cmd_sectorcmp(&sector1, &sector2, m).await
        }
        Commands::Peers { symbol } => commands::cmd_peers(&symbol, m).await,
        Commands::Insider { symbol } => commands::cmd_insider(&symbol, m).await,
        Commands::Ipo {
            cmd: Some(IpoCmd::Review { since, out }),
            ..
        } => commands::cmd_ipo_review(since, out.into()).await,
        Commands::Ipo {
            cmd:
                Some(IpoCmd::Calibrate {
                    csv,
                    since,
                    save,
                    print_const,
                    json,
                }),
            ..
        } => {
            let since = since.unwrap_or_else(|| {
                chrono::Local::now().date_naive() - chrono::Duration::days(3 * 365)
            });
            commands::cmd_ipo_calibrate(
                commands::CalibrateOptions {
                    csv,
                    since,
                    save,
                    print_const,
                },
                Format::from_flags(json, false),
            )
            .await
        }
        Commands::Ipo {
            cmd: None,
            symbol,
            board,
            capital,
            recent,
            rhp,
            rhp_template,
            out,
        } => {
            commands::cmd_ipo(
                symbol.as_deref(),
                board.into(),
                capital,
                recent as usize,
                rhp.as_deref(),
                rhp_template,
                out.into(),
            )
            .await
        }
        Commands::Earnings => commands::cmd_earnings(m).await,
        Commands::Surprise { universe } => commands::cmd_surprise(m, universe).await,
        Commands::Matrix { universe } => commands::cmd_matrix(m, universe).await,
        Commands::Picks {
            action:
                Some(PicksCmd::Review {
                    since,
                    horizon,
                    top,
                    out,
                }),
            ..
        } => {
            let top = top.map(|n| usize::try_from(n).unwrap_or(usize::MAX));
            commands::cmd_picks_review(m, since, horizon, top, out.into()).await
        }
        Commands::Picks {
            action: None,
            universe,
            cap,
            top,
            min_mcap,
            min_adv,
            horizon,
            out,
        } => {
            let floors = picks::Floors::for_market(m, cap, min_mcap, min_adv);
            commands::cmd_picks(m, universe, cap, floors, horizon, top, out.into()).await
        }
        Commands::Screen {
            screen,
            universe,
            cap,
            sort,
            rank,
            limit,
            fields,
            out,
        } => match screen {
            Some(spec) if !fields => {
                commands::cmd_screen(spec, m, universe, cap, sort, rank, limit, out.into()).await
            }
            _ => commands::cmd_screen_fields(m, out.into()),
        },
        Commands::Results {
            symbol,
            quarters,
            annual,
            holdings,
            universe,
            sort,
            out,
        } => {
            commands::cmd_results(
                symbol.as_deref(),
                quarters,
                annual,
                holdings,
                universe,
                sort,
                m,
                out.into(),
            )
            .await
        }
        Commands::Dividends { symbol, out } => {
            commands::cmd_dividends(&symbol, m, out.into()).await
        }

        Commands::Commodity { action, out } => {
            use commands::CommodityView as V;
            let (view, out) = match action {
                None => (V::Spot, out),
                Some(CommodityCmd::Spot { out }) => (V::Spot, out),
                Some(CommodityCmd::Futures { out }) => (V::Futures, out),
                Some(CommodityCmd::Etfs { out }) => (V::Etfs, out),
                Some(CommodityCmd::Sgb { out }) => (V::Sgb, out),
            };
            commands::cmd_commodity(view, out.into()).await
        }
        Commands::Bonds { action, out } => match action {
            None => commands::cmd_bonds_yields(out.into()).await,
            Some(BondsCmd::Yields { out }) => commands::cmd_bonds_yields(out.into()).await,
            Some(BondsCmd::List { query, out }) => {
                commands::cmd_bonds_list(query.as_deref(), out.into()).await
            }
            Some(BondsCmd::Calc {
                security,
                coupon,
                maturity,
                price,
                ytm,
                settle,
                tbill,
                dirty,
                out,
            }) => {
                let input = commands::CalcInput {
                    security: security.as_deref(),
                    coupon,
                    maturity,
                    price,
                    ytm,
                    settle,
                    tbill,
                    dirty,
                };
                commands::cmd_bonds_calc(input, out.into()).await
            }
        },
        Commands::Mf { action } => match action {
            MfCmd::Search { query, limit, json } => {
                commands::cmd_mf_search(&query.join(" "), limit, json).await
            }
            MfCmd::Nav { codes, json } => commands::cmd_mf_nav(&codes, json).await,
            MfCmd::History { code, period, json } => {
                commands::cmd_mf_history(code, &period, json).await
            }
            MfCmd::Sip {
                code,
                amount,
                period,
                json,
            } => commands::cmd_mf_sip(code, amount, &period, json).await,
            MfCmd::Screen {
                category,
                plan,
                sort,
                max_ter,
                limit,
                max,
                json,
            } => {
                let plan = match plan {
                    MfPlan::Direct => commands::PlanFilter::Direct,
                    MfPlan::Regular => commands::PlanFilter::Regular,
                    MfPlan::All => commands::PlanFilter::All,
                };
                let sort = match sort {
                    MfSort::Y1 => commands::ScreenSort::Return(12),
                    MfSort::Y3 => commands::ScreenSort::Return(36),
                    MfSort::Y5 => commands::ScreenSort::Return(60),
                    MfSort::Ter => commands::ScreenSort::Ter,
                };
                commands::cmd_mf_screen(&category.join(" "), plan, sort, max_ter, limit, max, json)
                    .await
            }
            MfCmd::Bleed {
                assumed_return,
                json,
            } => commands::cmd_mf_bleed(assumed_return, json, m).await,
            MfCmd::Overlap { a, b, json } => commands::cmd_mf_overlap(&a, &b, m, json).await,
        },
        Commands::Options {
            action,
            symbol,
            period,
        } => match action {
            Some(OptionsCmd::Chain {
                symbol,
                expiry,
                strikes,
                rate,
                div_yield,
                json,
            }) => {
                commands::cmd_options_chain(&symbol, expiry, strikes, rate, div_yield, m, json)
                    .await
            }
            Some(OptionsCmd::Pcr {
                symbol,
                expiry,
                json,
            }) => commands::cmd_options_pcr(&symbol, expiry, m, json).await,
            Some(OptionsCmd::Oi {
                symbol,
                expiry,
                top,
                json,
                explain,
            }) => commands::cmd_options_oi(&symbol, expiry, top, m, json, explain).await,
            Some(OptionsCmd::Maxpain {
                symbol,
                expiry,
                json,
            }) => commands::cmd_options_maxpain(&symbol, expiry, m, json).await,
            Some(OptionsCmd::Payoff {
                symbol,
                legs,
                strategy,
                width,
                expiry,
                lots,
                lot_size,
                rate,
                div_yield,
                iv,
                today,
                json,
            }) => {
                let args = commands::PayoffArgs {
                    legs,
                    strategy: strategy.map(Into::into),
                    width,
                    expiry,
                    lots,
                    lot_size,
                    rate_pct: rate,
                    div_yield_pct: div_yield,
                    iv_pct: iv,
                    today,
                    json,
                };
                commands::cmd_options_payoff(&symbol, args, m).await
            }
            Some(OptionsCmd::Moves { symbol, period }) => {
                commands::cmd_options(&symbol, &period, m).await
            }
            None => {
                let symbol = symbol.expect("clap requires SYMBOL without a subcommand");
                commands::cmd_options(&symbol, &period, m).await
            }
        },

        Commands::Backtest(args) => match args.action {
            Some(BacktestCmd::Portfolio {
                symbols,
                weights,
                rebalance,
                period,
                flags,
            }) => {
                commands::cmd_backtest_portfolio(
                    &symbols,
                    weights,
                    rebalance.into(),
                    &period,
                    flags.into(),
                    m,
                )
                .await
            }
            Some(BacktestCmd::Walkforward {
                symbol,
                train,
                test,
                period,
                flags,
            }) => {
                commands::cmd_backtest_walkforward(&symbol, train, test, &period, flags.into(), m)
                    .await
            }
            Some(BacktestCmd::Cpcv {
                symbol,
                groups,
                test_groups,
                purge,
                embargo,
                period,
                flags,
            }) => {
                let settings = backtest::cpcv::Settings {
                    groups: groups.into(),
                    test_groups: test_groups.into(),
                    purge,
                    embargo,
                };
                commands::cmd_backtest_cpcv(&symbol, settings, &period, flags.into(), m).await
            }
            Some(BacktestCmd::Strategies { files, json }) => {
                commands::cmd_backtest_strategies(&files, json)
            }
            None => match (args.universe, args.symbol) {
                (Some(u), _) => {
                    commands::cmd_backtest_universe(u, &args.period, args.flags.into()).await
                }
                (None, symbol) => {
                    let symbol = symbol.expect("clap requires a symbol without --universe");
                    commands::cmd_backtest(&symbol, &args.period, args.flags.into(), m).await
                }
            },
        },
        Commands::Sip {
            symbol,
            amount,
            period,
            out,
        } => commands::cmd_sip(&symbol, amount, &period, m, out.into()).await,
        Commands::Whatif {
            symbol,
            amount,
            date,
            out,
        } => commands::cmd_whatif(&symbol, amount, &date, m, out.into()).await,
        Commands::Intraday {
            amount,
            target,
            strategy,
        } => commands::cmd_intraday(amount, target, strategy.as_deref(), m).await,
        Commands::Longterm {
            amount,
            universe,
            json,
        } => commands::cmd_longterm(amount, m, universe, json).await,
        Commands::Daemon { mode, amount, once } => {
            commands::cmd_daemon(&value_name(mode), amount, m, once).await
        }
        Commands::Sim { action } => match action {
            Some(SimCmd::Reset { yes }) => commands::cmd_sim_reset(yes),
            Some(SimCmd::Start { amount, target }) => {
                commands::cmd_sim("start", amount, target, m).await
            }
            Some(SimCmd::Status) => commands::cmd_sim("status", None, None, m).await,
            Some(SimCmd::Settle { now }) => commands::cmd_sim_settle(now).await,
            Some(SimCmd::History { out }) => commands::cmd_sim_history(m, out.into()),
            Some(SimCmd::Replay { action }) => match action {
                ReplayCmd::List { out } => commands::cmd_replay_list(out.into()),
                ReplayCmd::Start {
                    scenario,
                    from,
                    to,
                    symbols,
                    benchmark,
                    capital,
                    costs,
                    out,
                } => {
                    let start = commands::ReplayStart {
                        scenario,
                        from,
                        to,
                        symbols,
                        benchmark,
                        capital,
                        costs,
                        fmt: out.into(),
                    };
                    commands::cmd_replay_start(start, m).await
                }
                ReplayCmd::Next { days, out } => commands::cmd_replay_next(days, out.into()),
                ReplayCmd::Buy {
                    symbol,
                    qty,
                    stop,
                    target,
                    out,
                } => commands::cmd_replay_order(
                    commands::OrderSide::Buy,
                    &symbol,
                    Some(qty),
                    stop,
                    target,
                    out.into(),
                ),
                ReplayCmd::Sell { symbol, qty, out } => commands::cmd_replay_order(
                    commands::OrderSide::Sell,
                    &symbol,
                    qty,
                    None,
                    None,
                    out.into(),
                ),
                ReplayCmd::Cancel { id } => commands::cmd_replay_cancel(id),
                ReplayCmd::Set {
                    symbol,
                    stop,
                    target,
                } => commands::cmd_replay_set(&symbol, stop, target),
                ReplayCmd::Status { out } => commands::cmd_replay_status(out.into()),
                ReplayCmd::Chart { symbol, days } => commands::cmd_replay_chart(&symbol, days),
                ReplayCmd::End { out } => commands::cmd_replay_end(out.into()),
            },
            Some(SimCmd::Challenge { action }) => match action {
                ChallengeCmd::List { out } => commands::cmd_challenge_list(out.into()),
                ChallengeCmd::Start { name, out } => {
                    commands::cmd_challenge_start(&name, m, out.into())
                }
                ChallengeCmd::Status { out } => commands::cmd_challenge_status(out.into()).await,
                ChallengeCmd::End { out } => commands::cmd_challenge_end(out.into()).await,
            },
            Some(SimCmd::Profile { out }) => commands::cmd_sim_profile(out.into()),
            Some(SimCmd::Card { svg, text }) => commands::cmd_sim_card(svg, text),
            Some(SimCmd::Deploy { action }) => match action {
                DeployCmd::List { out } => commands::cmd_sim_deploy_list(out.into()),
                DeployCmd::Show { name, out } => commands::cmd_sim_deploy_show(&name, out.into()),
                DeployCmd::Run { name, out } => {
                    commands::cmd_sim_deploy_run(name.as_deref(), out.into()).await
                }
                DeployCmd::Stop { name } => commands::cmd_sim_deploy_stop(&name),
                DeployCmd::Remove { name, yes } => commands::cmd_sim_deploy_remove(&name, yes),
            },
            Some(SimCmd::Drift { name, out }) => commands::cmd_sim_drift(&name, out.into()),
            None => commands::cmd_sim("help", None, None, m).await,
        },
        Commands::Report { what } => commands::cmd_report(&what, m).await,

        Commands::Portfolio { base, action, out } => match action {
            Some(PortfolioCmd::Add {
                symbol,
                shares,
                cost,
                date,
                force,
                currency,
                charges,
            }) => {
                commands::cmd_portfolio_add(
                    &symbol,
                    shares,
                    cost,
                    date.as_deref(),
                    force,
                    currency.as_deref(),
                    charges,
                    m,
                )
                .await
            }
            Some(PortfolioCmd::Sell {
                symbol,
                shares,
                price,
                date,
                preview,
                lots,
                lot_method,
                ..
            }) if preview => {
                commands::cmd_portfolio_sell_preview(
                    &symbol,
                    shares,
                    price,
                    date.as_deref(),
                    &lots,
                    lot_method,
                    m,
                )
                .await
            }
            Some(PortfolioCmd::Sell {
                symbol,
                shares,
                price,
                date,
                charges,
                lots,
                lot_method,
                ..
            }) => {
                commands::cmd_portfolio_sell(
                    &symbol,
                    shares,
                    price,
                    date.as_deref(),
                    charges,
                    &lots,
                    lot_method,
                    m,
                )
                .await
            }
            Some(PortfolioCmd::Lots {
                symbol,
                lot,
                date,
                qty,
                price,
                delete,
                undo_sale,
                out,
            }) => {
                let change = commands::LotChange {
                    lot,
                    date,
                    qty,
                    price,
                    delete,
                    undo_sale,
                };
                commands::cmd_portfolio_lots(&symbol, change, m, out.json).await
            }
            Some(PortfolioCmd::Actions { undo: true, .. }) => commands::cmd_portfolio_undo_action(),
            Some(PortfolioCmd::Actions { journal: true, .. }) => commands::cmd_portfolio_journal(),
            Some(PortfolioCmd::Actions { symbol, apply, .. }) => {
                commands::cmd_portfolio_actions(symbol.as_deref(), apply, m).await
            }
            Some(PortfolioCmd::Demerger {
                parent,
                child,
                ratio,
                cost_split,
                date,
            }) => {
                commands::cmd_portfolio_demerger(
                    &parent,
                    &child,
                    ratio.as_deref(),
                    cost_split,
                    date.as_deref(),
                    m,
                )
                .await
            }
            Some(PortfolioCmd::Rename { old, new }) => {
                commands::cmd_portfolio_rename(&old, &new, m)
            }
            Some(PortfolioCmd::ReturnOfCapital {
                symbol,
                per_share,
                date,
            }) => commands::cmd_portfolio_return_of_capital(&symbol, per_share, &date, m),
            Some(PortfolioCmd::Sync {
                broker,
                apply,
                out: sync_out,
            }) => commands::cmd_portfolio_sync(broker, apply, sync_out.into()).await,
            Some(PortfolioCmd::Remove { symbol, yes }) => {
                commands::cmd_portfolio_remove(&symbol, yes, m).await
            }
            Some(PortfolioCmd::Restore { n, out }) => {
                commands::cmd_portfolio_restore(n, out.into())
            }
            Some(PortfolioCmd::List) => commands::cmd_portfolio_list(),
            Some(PortfolioCmd::Export { format, output }) => pta_export::cmd_export(
                match format {
                    JournalFormat::Beancount => pta_export::Format::Beancount,
                    JournalFormat::Hledger => pta_export::Format::Hledger,
                },
                output.as_deref(),
                m,
            ),
            Some(PortfolioCmd::Benchmark {
                benchmark,
                period,
                out: bench,
            }) => {
                commands::cmd_portfolio_benchmark(
                    benchmark.as_deref(),
                    &period,
                    m,
                    base.as_deref(),
                    bench.into(),
                )
                .await
            }
            Some(PortfolioCmd::Pme {
                benchmark,
                out: pme_out,
            }) => {
                commands::cmd_portfolio_pme(
                    benchmark.as_deref(),
                    m,
                    base.as_deref(),
                    pme_out.into(),
                )
                .await
            }
            Some(PortfolioCmd::Show { out: show }) => {
                commands::cmd_portfolio_show(m, base.as_deref(), out.or(show)).await
            }
            Some(PortfolioCmd::Target { action }) => match action {
                Some(TargetCmd::Set { key, percentage }) => {
                    commands::cmd_portfolio_target_set(&key, percentage, m)
                }
                Some(TargetCmd::Show { json }) => commands::cmd_portfolio_target_show(m, json),
                Some(TargetCmd::Remove { key }) => commands::cmd_portfolio_target_remove(&key, m),
                Some(TargetCmd::Clear) => commands::cmd_portfolio_target_clear(),
                Some(TargetCmd::Drift {
                    percentage: Some(percentage),
                    ..
                }) => commands::cmd_portfolio_target_drift(percentage),
                Some(TargetCmd::Drift {
                    percentage: None,
                    json,
                }) => commands::cmd_portfolio_target_drift_report(m, json).await,
                None => commands::cmd_portfolio_target_show(m, false),
            },
            Some(PortfolioCmd::Rebalance { opts }) => {
                let (args, json) = opts.into_args()?;
                commands::cmd_rebalance(&args, json, m).await
            }
            Some(PortfolioCmd::Analyze { quick, groups, out }) => {
                commands::cmd_portfolio_analyze(m, base.as_deref(), quick, groups, out.into()).await
            }
            Some(PortfolioCmd::Review { horizon, out }) => {
                commands::cmd_portfolio_review(m, base.as_deref(), horizon.into(), out.into()).await
            }
            Some(PortfolioCmd::Checkup { offline, out }) => {
                commands::cmd_portfolio_checkup(m, base.as_deref(), offline, out.into()).await
            }
            Some(PortfolioCmd::Wrap {
                year,
                fy,
                redact,
                offline,
                json,
            }) => {
                commands::cmd_portfolio_wrap(
                    m,
                    base.as_deref(),
                    year.as_deref(),
                    fy.as_deref(),
                    redact,
                    offline,
                    json,
                )
                .await
            }
            Some(PortfolioCmd::Xray { json }) => {
                commands::cmd_portfolio_xray(None, m, base.as_deref(), json).await
            }
            Some(PortfolioCmd::Income {
                months,
                by_holding,
                out: inc_out,
            }) => {
                commands::cmd_income(months, by_holding, m, base.as_deref(), out.or(inc_out)).await
            }
            Some(PortfolioCmd::Dividends {
                months,
                by_holding,
                out: inc_out,
            }) => {
                commands::cmd_income(months, by_holding, m, base.as_deref(), out.or(inc_out)).await
            }
            None => commands::cmd_portfolio_show(m, base.as_deref(), out.into()).await,
        },
        Commands::Watch { action, out } => match action {
            Some(WatchCmd::Add { symbols, force }) => {
                commands::cmd_watchlist("add", &symbols, force, m).await
            }
            Some(WatchCmd::Remove { symbols }) => {
                commands::cmd_watchlist("remove", &symbols, false, m).await
            }
            Some(WatchCmd::Show { out: show }) => commands::cmd_watchlist_show(out.or(show)).await,
            None => commands::cmd_watchlist_show(out.into()).await,
        },
        Commands::Alert { action, out } => match action {
            Some(AlertCmd::Add {
                symbol,
                condition,
                target,
                period,
                force,
                on_close,
                cross,
            }) => {
                let condition = value_name(condition);
                let period = period.map(|p| p as usize);
                let opts = crate::alerts::AddOptions {
                    force,
                    on_close,
                    cross,
                };
                commands::cmd_alert_add(&symbol, &condition, target, period, opts, m).await
            }
            Some(AlertCmd::Remove { index }) => commands::cmd_alert_remove(index),
            Some(AlertCmd::Check { out: check }) => commands::cmd_alert_check(out.or(check)).await,
            Some(AlertCmd::List { out: list }) => commands::cmd_alert_list(out.or(list)),
            Some(AlertCmd::Watch { interval, once }) => {
                commands::cmd_alert_watch(interval, once, m).await
            }
            None => commands::cmd_alert_list(out.into()),
        },
        Commands::Calendar {
            symbols,
            days,
            holdings,
            watchlist,
            out,
        } => {
            let scope = match (holdings, watchlist) {
                (true, _) => commands::CalendarScope::Portfolio,
                (_, true) => commands::CalendarScope::Watchlist,
                _ => commands::CalendarScope::Both,
            };
            commands::cmd_calendar(&symbols, days, scope, m, out.into()).await
        }
        Commands::Income {
            action,
            months,
            by_holding,
            base,
            out,
        } => match action {
            Some(IncomeAction::Upcoming { days, out: up_out }) => {
                commands::cmd_income_upcoming(days, m, out.or(up_out)).await
            }
            None => commands::cmd_income(months, by_holding, m, base.as_deref(), out.into()).await,
        },
        Commands::Export { what } => commands::cmd_export(&value_name(what), m).await,
        Commands::Import {
            source,
            file,
            replace,
            sheet,
            password,
            account,
            format,
        } => {
            if matches!(source, ImportSource::EquityComp) {
                let Some(format) = format else {
                    anyhow::bail!(
                        "`import equity-comp` needs --format etrade|schwab|fidelity|shareworks|generic"
                    );
                };
                let args = commands::EquityImportArgs::basic(file, format, account, sheet, replace);
                return commands::cmd_equity_import(args, m).await;
            }
            if format.is_some() {
                anyhow::bail!("--format is for `import equity-comp` only");
            }
            let account = commands::account_name(account.as_deref())?;
            if matches!(source, ImportSource::Cas) {
                commands::cmd_import_cas(
                    &file,
                    password.as_deref(),
                    replace,
                    sheet.as_deref(),
                    account.as_deref(),
                    m,
                )
                .await
            } else {
                commands::cmd_import(
                    &value_name(source),
                    &file,
                    replace,
                    sheet.as_deref(),
                    account.as_deref(),
                    m,
                )
                .await
            }
        }
        Commands::Wealth => commands::cmd_wealth(m).await,
        Commands::Networth { action, report } => {
            let one = matches!(
                sources.portfolio,
                config::Source::Flag | config::Source::Env
            );
            commands::run_networth(action, report, m, one).await
        }
        Commands::EquityComp { action, report } => {
            commands::run_equity_comp(action, report, m).await
        }
        Commands::Rebalance { opts } => {
            let (args, json) = opts.into_args()?;
            commands::cmd_rebalance(&args, json, m).await
        }
        Commands::Harvest {
            carry_st,
            carry_lt,
            lot_method,
            out,
        } => {
            for v in [carry_st, carry_lt].into_iter().flatten() {
                if !(v >= 0.0 && v.is_finite()) {
                    anyhow::bail!("Losses brought forward must be positive amounts, got {v}");
                }
            }
            let carry = commands::CarriedForward {
                short_term: carry_st.unwrap_or(0.0),
                long_term: carry_lt.unwrap_or(0.0),
            };
            // Gold, silver, international and debt ETFs by NSE category
            // (cached); only Indian tax rules need it.
            if m == Market::In {
                crate::offmarket::load_etf_categories().await;
            }
            commands::cmd_harvest(m, out.into(), carry, lot_method).await
        }
        Commands::Tax {
            action,
            country,
            out,
        } => match action {
            Some(TaxCmd::Export {
                country,
                fy,
                out,
                json,
                schedule,
                audit_pack,
                slab,
                withholding,
            }) => {
                let country = match country {
                    Some(c) => value_name(c),
                    None if m == Market::Us => "us".into(),
                    None => "in".into(),
                };
                let india = country == "in";
                if !india && (audit_pack.is_some() || schedule != commands::ExportSchedule::Cg) {
                    anyhow::bail!("--audit-pack and --schedule are for `tax export in`");
                }
                if audit_pack.is_some() && schedule != commands::ExportSchedule::Cg {
                    anyhow::bail!(
                        "--audit-pack covers capital gains (Schedule CG): drop --schedule, or run --schedule on its own"
                    );
                }
                if let Some(dir) = audit_pack {
                    crate::offmarket::load_etf_categories().await;
                    commands::cmd_tax_audit_pack(fy.as_deref(), &dir).await
                } else if schedule != commands::ExportSchedule::Cg {
                    commands::cmd_tax_export_schedule(
                        schedule,
                        fy.as_deref(),
                        slab,
                        withholding,
                        out.as_deref(),
                        json,
                    )
                    .await
                } else {
                    if india {
                        crate::offmarket::load_etf_categories().await;
                    }
                    commands::cmd_tax_export(&country, fy.as_deref(), out.as_deref(), json).await
                }
            }
            Some(TaxCmd::Reconcile {
                file,
                broker,
                fy,
                all_accounts,
                format,
            }) => {
                crate::offmarket::load_etf_categories().await;
                commands::cmd_tax_reconcile(
                    &file,
                    broker,
                    fy.as_deref(),
                    all_accounts,
                    format.into(),
                )
                .await
            }
            Some(TaxCmd::Income {
                fy,
                out,
                withholding,
                format,
            }) => {
                commands::cmd_tax_income(fy.as_deref(), format.into(), out.as_deref(), withholding)
                    .await
            }
            Some(TaxCmd::Foreign {
                fy,
                year,
                slab,
                withholding,
                json,
            }) => commands::cmd_tax_foreign(fy.as_deref(), year, slab, withholding, json).await,
            Some(TaxCmd::Advance {
                fy,
                paid,
                record,
                slab,
                json,
            }) => {
                crate::offmarket::load_etf_categories().await;
                commands::cmd_tax_advance(fy.as_deref(), &paid, slab, record, json).await
            }
            None => {
                let country = country.expect("clap requires COUNTRY without a subcommand");
                let country = value_name(country);
                if country == "in" {
                    crate::offmarket::load_etf_categories().await;
                }
                commands::cmd_tax(&country, m, out.into()).await
            }
        },
        Commands::Goal { action } => run_goal(action, m).await,
        Commands::Divcal => commands::cmd_divcal(m).await,
        Commands::Pcorr => commands::cmd_pcorr(m).await,

        Commands::Trade { broker, action } => {
            use brokers::Side;
            use commands::TradeAction as A;
            let order = |side, symbol, qty, prices: PriceFlags, flags: OrderFlags| A::Order {
                side,
                symbol,
                qty,
                limit: prices.limit,
                trigger: prices.trigger,
                opts: flags.into(),
            };
            let gtt = |side, symbol, qty, trigger, limit, flags: OrderFlags| A::GttCreate {
                side,
                symbol,
                qty,
                trigger,
                limit,
                opts: flags.into(),
            };
            let action = match action {
                TradeCmd::Setup => A::Setup,
                TradeCmd::Config { keyring } => A::Config { keyring },
                TradeCmd::Login => A::Login,
                TradeCmd::Holdings => A::Holdings,
                TradeCmd::Positions => A::Positions,
                TradeCmd::Orders => A::Orders,
                TradeCmd::Buy {
                    symbol,
                    qty,
                    prices,
                    flags,
                } => order(Side::Buy, symbol, qty, prices, flags),
                TradeCmd::Sell {
                    symbol,
                    qty,
                    prices,
                    flags,
                } => order(Side::Sell, symbol, qty, prices, flags),
                TradeCmd::Limit {
                    symbol,
                    qty,
                    price,
                    flags,
                } => order(
                    Side::Buy,
                    symbol,
                    qty,
                    PriceFlags {
                        limit: Some(price),
                        trigger: None,
                    },
                    flags,
                ),
                TradeCmd::Gtt { action } => match action {
                    GttCmd::Buy {
                        symbol,
                        qty,
                        trigger,
                        limit,
                        flags,
                    } => gtt(Side::Buy, symbol, qty, trigger, limit, flags),
                    GttCmd::Sell {
                        symbol,
                        qty,
                        trigger,
                        limit,
                        flags,
                    } => gtt(Side::Sell, symbol, qty, trigger, limit, flags),
                    GttCmd::List { notify, out } => A::GttList {
                        notify,
                        format: out.into(),
                    },
                    GttCmd::Cancel { id, flags } => A::GttCancel {
                        id,
                        opts: flags.into(),
                    },
                },
                TradeCmd::Selftest {
                    redact_amounts,
                    out,
                } => A::Selftest {
                    redact_amounts,
                    format: out.into(),
                },
                TradeCmd::Sync {
                    since,
                    apply,
                    notify,
                    out,
                } => A::Sync {
                    since,
                    apply,
                    notify,
                    format: out.into(),
                },
            };
            commands::cmd_trade(broker, action, m).await
        }

        Commands::Tui { interval, snapshot } => {
            commands::cmd_tui(interval, snapshot.as_deref(), m).await
        }
        Commands::Serve {
            bind,
            allow_remote,
            open,
        } => commands::cmd_serve(&bind, allow_remote, open, m).await,
        Commands::Statusbar {
            format,
            symbols,
            max,
            refresh,
            pct_only,
        } => commands::cmd_statusbar(m, format, &symbols, max as usize, refresh, pct_only).await,
        Commands::Ask {
            question,
            interactive,
            continue_last,
            resume,
            sessions,
            playbook,
            auto,
            max_steps,
            max_tokens,
            out,
        } => {
            if sessions {
                return commands::cmd_ask_sessions(out.json);
            }
            let opts = ask::AskOptions {
                max_steps: max_steps as usize,
                token_budget: max_tokens,
                // The global --verbose also shows each tool call.
                verbose: netlog::verbose_flag(),
                ..Default::default()
            };
            let req = commands::AskRequest {
                question: question.join(" "),
                interactive,
                session: match (continue_last, resume) {
                    (_, Some(id)) => commands::AskSession::Id(id),
                    (true, None) => commands::AskSession::Latest,
                    _ => commands::AskSession::New,
                },
                playbook,
                auto,
            };
            commands::cmd_ask(req, opts, m, out.json).await
        }
        Commands::Connect {
            clients,
            all,
            list,
            remove,
            allow_writes,
            allow_portfolio,
            no_skill,
            dry_run,
            out,
        } => commands::cmd_connect(
            commands::ConnectOptions {
                clients,
                all,
                list,
                remove,
                writes: allow_writes || allow_portfolio,
                portfolio: allow_portfolio,
                skill: !no_skill,
                dry_run,
            },
            out.json,
        ),
        Commands::Undo {
            id,
            list,
            force,
            out,
        } => commands::cmd_undo(id, list, force, out.json),
        Commands::Mcp {
            http,
            allow_remote,
            allow_orders,
            allow_writes,
            allow_portfolio,
            list_tools,
        } => {
            let access = commands::McpAccess {
                orders: allow_orders,
                writes: allow_writes || allow_portfolio,
                portfolio: allow_portfolio,
            };
            commands::cmd_mcp(http.as_deref(), allow_remote, access, list_tools, m).await
        }
        Commands::Profile(args) => match args.action {
            Some(ProfileCmd::Show { out: sub_out }) => {
                let fmt = Format::from_flags(args.out.json || sub_out.json, false);
                commands::cmd_profile_show(fmt)
            }
            Some(ProfileCmd::Set {
                mode,
                risk,
                tax_slab,
                tax_regime,
                horizon_years,
                max_stock_weight,
                max_smallcap_weight,
                risk_per_trade,
                residence,
                out: set_out,
            }) => {
                let fmt = Format::from_flags(args.out.json || set_out.json, false);
                let spec_str = mode.map(|s| s.canonical());
                let update = config::ProfileUpdate {
                    mode: mode.map(|s| s.mode),
                    risk: risk.or_else(|| mode.and_then(|s| s.risk)),
                    tax_slab,
                    tax_regime,
                    horizon_years,
                    max_stock_weight,
                    max_smallcap_weight,
                    risk_per_trade,
                    residence,
                };
                commands::cmd_profile_set(spec_str.as_deref(), update, fmt)
            }
            Some(ProfileCmd::Reset) => commands::cmd_profile_reset(),
            None => commands::cmd_profile_show(args.out.into()),
        },
        Commands::Config { action } => match action {
            Some(ConfigCmd::Path) => commands::cmd_config_path(),
            Some(ConfigCmd::Init { force }) => commands::cmd_config_init(force),
            Some(ConfigCmd::Show { out }) => {
                commands::cmd_config_show(m, sources, &periods, out.into())
            }
            None => commands::cmd_config_show(m, sources, &periods, Format::Table),
        },

        Commands::Backup { action } => {
            let src = |fd: Option<u32>| match fd {
                Some(n) => backup::PassphraseSource::Fd(n),
                None => backup::PassphraseSource::EnvOrPrompt,
            };
            match action {
                BackupCmd::Export {
                    path,
                    passphrase_fd,
                } => backup::cmd_export(path, src(passphrase_fd)),
                BackupCmd::Restore {
                    path,
                    dry_run,
                    passphrase_fd,
                } => backup::cmd_restore(&path, dry_run, src(passphrase_fd)),
            }
        }
        Commands::Continuity { action } => match action {
            ContinuityCmd::Add {
                name,
                institution,
                fields,
            } => commands::cmd_continuity_add(&name, fields.into_change(Some(institution), false)),
            ContinuityCmd::Edit {
                name,
                institution,
                fields,
                unlink_portfolio,
            } => commands::cmd_continuity_edit(
                &name,
                fields.into_change(institution, unlink_portfolio),
            ),
            ContinuityCmd::Remove { name } => commands::cmd_continuity_remove(&name),
            ContinuityCmd::List { out } => commands::cmd_continuity_list(out.json),
            ContinuityCmd::Household {
                executor,
                tax_adviser,
                backup_location,
                passphrase_location,
            } => commands::cmd_continuity_household(continuity::HouseholdChange {
                executor,
                tax_adviser,
                backup_location,
                passphrase_location,
            }),
            ContinuityCmd::Check { out } => commands::cmd_continuity_check(out.json),
            ContinuityCmd::Export {
                output,
                format,
                redact_amounts,
                force,
            } => commands::cmd_continuity_export(output, format, redact_amounts, force),
        },
        Commands::Today {
            days,
            no_news,
            limit,
            out,
        } => commands::cmd_today(m, days, no_news, limit, out.json).await,
        Commands::Hot {
            cap,
            universe,
            limit,
            out,
        } => commands::cmd_hot(m, cap, universe, limit, out.json).await,
        Commands::Monitor { action } => match action {
            None => commands::cmd_monitor("status", false, false, m).await,
            Some(MonitorCmd::Status { out }) => {
                commands::cmd_monitor("status", false, out.json, m).await
            }
            Some(MonitorCmd::Run { notify, out }) => {
                commands::cmd_monitor("run", notify, out.json, m).await
            }
        },
        Commands::Digest { send, out } => commands::cmd_digest(send, out.json, m).await,
        Commands::Telegram { once } => commands::cmd_telegram_bot(once, m).await,
        Commands::Notify { action } => match action {
            Some(NotifyCmd::Test) => commands::cmd_notify("test").await,
            Some(NotifyCmd::Status) | None => commands::cmd_notify("status").await,
        },

        Commands::Update { check } => commands::cmd_update(check).await,
        Commands::Feedback { kind, print } => commands::cmd_feedback(kind, print),
        Commands::Completions { shell } => {
            clap_complete::generate(
                shell,
                &mut Cli::command(),
                "stockwise",
                &mut std::io::stdout(),
            );
            Ok(())
        }
        Commands::Man { dir } => cmd_man(dir.as_deref()),
    }
}

/// Existing savings from `--savings`, or from the portfolio when linked.
async fn goal_savings(
    savings: Option<f64>,
    link: &GoalLink,
    m: Market,
) -> anyhow::Result<(f64, Option<commands::Linked>)> {
    if savings.is_some() && (link.from_portfolio || !link.holdings.is_empty()) {
        anyhow::bail!("Use either --savings or --from-portfolio / --holdings, not both");
    }
    match commands::goal_linked(link.from_portfolio, &link.holdings, m).await? {
        Some(l) => Ok((l.value, Some(l))),
        None => Ok((savings.unwrap_or(0.0), None)),
    }
}

fn sip_request(
    target: f64,
    months: u32,
    return_pct: Option<f64>,
    inflation: Option<f64>,
    tax: GoalTaxFlags,
    net: bool,
    glide: bool,
    step_up: f64,
    savings: f64,
) -> goals::SipRequest {
    let mut req = goals::SipRequest::new(target, months, goals::Region::Other);
    req.return_pct = return_pct;
    req.inflation_pct = inflation;
    req.tax_kind = tax.tax;
    req.slab_pct = tax.slab;
    req.exit_load_pct = tax.exit_load;
    req.net = net;
    req.glide = glide;
    req.step_up_pct = step_up;
    req.savings = savings;
    req
}

async fn run_goal(action: Option<GoalCmd>, m: Market) -> anyhow::Result<()> {
    let Some(action) = action else {
        return commands::cmd_goal_list(m, false).await;
    };
    match action {
        GoalCmd::Sip {
            target,
            horizon,
            return_pct,
            inflation,
            tax,
            net,
            glide_path,
            sip,
            link,
        } => {
            commands::check_tax_region(tax.tax, m)?;
            let months = horizon.months()?;
            let (savings, _) = goal_savings(sip.savings, &link, m).await?;
            let req = sip_request(
                target,
                months,
                return_pct,
                inflation,
                tax,
                net,
                glide_path,
                sip.step_up,
                savings,
            );
            commands::cmd_goal_sip(req, m, sip.out.json)
        }
        GoalCmd::Retire {
            monthly_expense,
            years_to_retire,
            years_in_retirement,
            inflation,
            return_pre,
            return_post,
            monthly_income,
            buffer_years,
            legacy,
            sip,
            link,
        } => {
            let (savings, _) = goal_savings(sip.savings, &link, m).await?;
            commands::cmd_goal_retire(
                commands::RetireArgs {
                    monthly_expense,
                    years_to_retire,
                    years_in_retirement,
                    inflation_pct: inflation,
                    return_pre_pct: return_pre,
                    return_post_pct: return_post,
                    step_up_pct: sip.step_up,
                    savings,
                    monthly_income: monthly_income.unwrap_or(0.0),
                    buffer_years,
                    legacy: legacy.unwrap_or(0.0),
                },
                m,
                sip.out.json,
            )
        }
        GoalCmd::Education {
            cost,
            horizon,
            inflation,
            return_pct,
            tax,
            net,
            glide_path,
            sip,
            link,
        } => {
            commands::check_tax_region(tax.tax, m)?;
            let months = horizon.months()?;
            let (savings, _) = goal_savings(sip.savings, &link, m).await?;
            let req = sip_request(
                cost,
                months,
                return_pct,
                None,
                tax,
                net,
                glide_path,
                sip.step_up,
                savings,
            );
            commands::cmd_goal_education(cost, inflation, req, m, sip.out.json)
        }
        GoalCmd::Swp {
            corpus,
            withdrawal,
            inflation,
            return_pct,
            years,
            fd_return,
            slab,
            cost,
            link,
            out,
        } => {
            let linked = commands::goal_linked(link.from_portfolio, &link.holdings, m).await?;
            let (corpus, cost) = match (corpus, linked) {
                (Some(_), Some(_)) => {
                    anyhow::bail!("Use either --corpus or --from-portfolio / --holdings, not both")
                }
                (Some(c), None) => (c, cost),
                (None, Some(l)) => (l.value, cost.or(Some(l.cost))),
                (None, None) => anyhow::bail!("Give --corpus, --from-portfolio or --holdings"),
            };
            commands::cmd_goal_swp(
                commands::SwpArgs {
                    corpus,
                    cost,
                    withdrawal,
                    inflation_pct: inflation,
                    return_pct,
                    years,
                    fd_return_pct: fd_return,
                    slab_pct: slab,
                },
                m,
                out.json,
            )
        }
        GoalCmd::Emergency {
            monthly_expense,
            months_cover,
            horizon,
            savings,
            return_pct,
            link,
            out,
        } => {
            let (liquid, _) = goal_savings(savings, &link, m).await?;
            let plan = commands::emergency_plan(
                monthly_expense,
                months_cover,
                liquid,
                horizon,
                return_pct,
                m,
            );
            commands::cmd_goal_emergency(plan, m, out.json)
        }
        GoalCmd::Prepay {
            principal,
            loan_rate,
            remaining_months,
            extra,
            lump_sum,
            return_pct,
            tax,
            out,
        } => {
            commands::check_tax_region(tax.tax, m)?;
            if extra.is_none() && lump_sum.is_none() {
                anyhow::bail!("Give --extra (a monthly amount) and/or --lump-sum");
            }
            commands::cmd_goal_prepay(
                commands::PrepayArgs {
                    principal,
                    loan_rate_pct: loan_rate,
                    remaining_months,
                    extra: extra.unwrap_or(0.0),
                    lump_sum: lump_sum.unwrap_or(0.0),
                    return_pct,
                    tax: tax.tax,
                    slab_pct: tax.slab,
                },
                m,
                out.json,
            )
        }
        GoalCmd::Add {
            name,
            target,
            by,
            inflation,
            holdings,
            return_pct,
        } => commands::cmd_goal_add(commands::GoalAdd {
            name,
            target,
            by,
            inflation_pct: inflation,
            holdings,
            return_pct,
        }),
        GoalCmd::List { out } => commands::cmd_goal_list(m, out.json).await,
        GoalCmd::Show { name, out } => commands::cmd_goal_show(&name, m, out.json).await,
        GoalCmd::Remove { name } => commands::cmd_goal_remove(&name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test runner threads on Windows default to a 1 MiB stack. Parsing heavy
    /// clap command trees can exceed that in debug builds, so run those tests
    /// on an explicit [`MAIN_STACK_SIZE`] thread.
    fn run_on_large_stack<F, R>(f: F) -> R
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        std::thread::Builder::new()
            .name("test-large-stack".into())
            .stack_size(MAIN_STACK_SIZE)
            .spawn(f)
            .expect("spawn test thread")
            .join()
            .unwrap_or_else(|e| std::panic::resume_unwind(e))
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn every_command_is_in_exactly_one_help_group() {
        let cmd = Cli::command();
        let mut names: Vec<String> = cmd
            .get_subcommands()
            .map(|c| c.get_name().to_string())
            .collect();
        names.push("help".into());
        for name in &names {
            let hits = GROUPS
                .iter()
                .filter(|(_, cmds)| cmds.contains(&name.as_str()))
                .count();
            assert_eq!(hits, 1, "`{name}` must be in exactly one help group");
        }
        let grouped: usize = GROUPS.iter().map(|(_, cmds)| cmds.len()).sum();
        assert_eq!(grouped, names.len(), "help groups list an unknown command");
    }

    #[test]
    fn man_page_lists_every_command() {
        let mut page = Vec::new();
        clap_mangen::Man::new(Cli::command())
            .render(&mut page)
            .unwrap();
        let page = String::from_utf8(page).unwrap();
        for sub in Cli::command().get_subcommands() {
            // roff escapes every hyphen: `equity-comp` is `equity\-comp`.
            let reference = format!("stockwise\\-{}(1)", sub.get_name().replace('-', "\\-"));
            assert!(page.contains(&reference), "man page is missing {reference}");
        }
    }

    #[test]
    fn man_dir_writes_a_page_per_command() {
        let dir = std::env::temp_dir().join(format!("stockwise-man-{}", std::process::id()));
        cmd_man(Some(&dir)).unwrap();
        for page in [
            "stockwise.1",
            "stockwise-quote.1",
            "stockwise-portfolio-add.1",
            "stockwise-trade-buy.1",
        ] {
            assert!(dir.join(page).is_file(), "{page} was not written");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn commodity_and_bonds_commands_parse() {
        for args in [
            vec!["stockwise", "commodity"],
            vec!["stockwise", "commodity", "--json"],
            vec!["stockwise", "commodity", "spot", "--csv"],
            vec!["stockwise", "commodity", "futures"],
            vec!["stockwise", "commodity", "etfs", "--json"],
            vec!["stockwise", "commodity", "sgb", "--csv"],
            vec!["stockwise", "bonds"],
            vec!["stockwise", "bonds", "--csv"],
            vec!["stockwise", "bonds", "yields", "--json"],
            vec!["stockwise", "bonds", "list", "2033"],
            vec![
                "stockwise",
                "bonds",
                "calc",
                "718GS2033",
                "--price",
                "101.25",
            ],
            vec!["stockwise", "bonds", "calc", "718GS2033", "--ytm", "-0.5"],
            vec![
                "stockwise",
                "bonds",
                "calc",
                "--coupon",
                "7.1%",
                "--maturity",
                "2034-04-08",
                "--price",
                "99.5",
                "--dirty",
                "--json",
            ],
            vec![
                "stockwise",
                "bonds",
                "calc",
                "--tbill",
                "--maturity",
                "2027-01-14",
                "--price",
                "98.6",
            ],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        for args in [
            // Neither a price nor a yield.
            vec!["stockwise", "bonds", "calc", "718GS2033"],
            // Both.
            vec![
                "stockwise",
                "bonds",
                "calc",
                "718GS2033",
                "--price",
                "100",
                "--ytm",
                "7",
            ],
            // No security and no maturity.
            vec!["stockwise", "bonds", "calc", "--price", "100"],
            vec!["stockwise", "bonds", "calc", "X", "--price", "-1"],
            vec![
                "stockwise",
                "bonds",
                "calc",
                "X",
                "--price",
                "99",
                "--tbill",
                "--dirty",
            ],
            vec!["stockwise", "commodity", "spot", "sgb"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?} should fail");
        }
    }

    #[test]
    fn continuity_commands_parse() {
        run_on_large_stack(|| {
            for args in [
                vec![
                    "stockwise",
                    "continuity",
                    "add",
                    "zerodha",
                    "--institution",
                    "Zerodha",
                    "--account-id",
                    "1208160012345678",
                    "--jurisdiction",
                    "IN",
                    "--wrapper",
                    "demat",
                    "--nominee",
                    "yes",
                    "--notes",
                    "support@zerodha.com",
                    "--link-portfolio",
                    "default",
                    "--lot-account",
                    "zerodha",
                ],
                vec![
                    "stockwise",
                    "continuity",
                    "edit",
                    "zerodha",
                    "--nominee",
                    "no",
                ],
                vec![
                    "stockwise",
                    "continuity",
                    "edit",
                    "zerodha",
                    "--unlink-portfolio",
                ],
                vec!["stockwise", "continuity", "edit", "zerodha", "--notes", ""],
                vec!["stockwise", "continuity", "remove", "zerodha"],
                vec!["stockwise", "continuity", "list"],
                vec!["stockwise", "continuity", "list", "--json"],
                vec!["stockwise", "continuity", "household"],
                vec![
                    "stockwise",
                    "continuity",
                    "household",
                    "--executor",
                    "Asha",
                    "--tax-adviser",
                    "CA Mehta",
                    "--backup-location",
                    "Drive",
                    "--passphrase-location",
                    "1Password",
                ],
                vec!["stockwise", "continuity", "check"],
                vec!["stockwise", "continuity", "check", "--json"],
                vec!["stockwise", "continuity", "export"],
                vec![
                    "stockwise",
                    "continuity",
                    "export",
                    "--output",
                    "dossier.md",
                    "--redact-amounts",
                ],
                vec![
                    "stockwise",
                    "continuity",
                    "export",
                    "-o",
                    "d.html",
                    "--format",
                    "HTML",
                    "--force",
                ],
                vec!["stockwise", "continuity", "export", "--format", "markdown"],
            ] {
                assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
            }
            for args in [
                // A new account needs its institution.
                vec!["stockwise", "continuity", "add", "zerodha"],
                vec!["stockwise", "continuity", "add", "--institution", "Zerodha"],
                vec![
                    "stockwise",
                    "continuity",
                    "add",
                    "x",
                    "--institution",
                    "X",
                    "--nominee",
                    "maybe",
                ],
                vec![
                    "stockwise",
                    "continuity",
                    "edit",
                    "x",
                    "--unlink-portfolio",
                    "--link-portfolio",
                    "us",
                ],
                vec![
                    "stockwise",
                    "continuity",
                    "add",
                    "x",
                    "--institution",
                    "X",
                    "--link-portfolio",
                    "bad name",
                ],
                vec!["stockwise", "continuity", "export", "--format", "pdf"],
                vec!["stockwise", "continuity", "check", "--csv"],
                vec!["stockwise", "continuity"],
            ] {
                assert!(Cli::try_parse_from(&args).is_err(), "{args:?} should fail");
            }
            let cli = Cli::try_parse_from([
                "stockwise",
                "continuity",
                "edit",
                "zerodha",
                "--nominee",
                "no",
                "--link-portfolio",
                "Default",
            ])
            .unwrap();
            let Commands::Continuity {
                action:
                    ContinuityCmd::Edit {
                        name,
                        institution,
                        fields,
                        unlink_portfolio,
                    },
            } = cli.command
            else {
                panic!("not continuity edit");
            };
            assert_eq!(name, "zerodha");
            assert!(institution.is_none() && !unlink_portfolio);
            let change = fields.into_change(institution, unlink_portfolio);
            assert_eq!(change.nominee, Some(false));
            assert_eq!(change.portfolio, Some(Some("default".to_string())));
            let cli =
                Cli::try_parse_from(["stockwise", "continuity", "export", "-o", "x.html"]).unwrap();
            let Commands::Continuity {
                action: ContinuityCmd::Export { output, format, .. },
            } = cli.command
            else {
                panic!("not continuity export");
            };
            assert_eq!(output.as_deref(), Some(std::path::Path::new("x.html")));
            assert!(format.is_none());
        });
    }

    #[test]
    fn global_and_commodity_markets_parse() {
        use market::Exchange;
        for (flag, want) in [
            ("uk", Market::Global(Exchange::Uk)),
            ("UK", Market::Global(Exchange::Uk)),
            ("lse", Market::Global(Exchange::Uk)),
            ("de", Market::Global(Exchange::De)),
            ("jp", Market::Global(Exchange::Jp)),
            ("hk", Market::Global(Exchange::Hk)),
            ("sg", Market::Global(Exchange::Sg)),
            ("ca", Market::Global(Exchange::Ca)),
            ("au", Market::Global(Exchange::Au)),
            ("commodity", Market::Commodity),
        ] {
            let cli = Cli::try_parse_from(["stockwise", "quote", "X", "-m", flag]).unwrap();
            assert_eq!(cli.market, want, "-m {flag}");
        }
        assert!(Cli::try_parse_from(["stockwise", "quote", "X", "-m", "mars"]).is_err());
        let cli = Cli::try_parse_from(["stockwise", "markets", "--global"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Markets { global: true, .. }
        ));
    }

    #[test]
    fn forecast_default_period_has_enough_history() {
        let cli = Cli::try_parse_from(["stockwise", "forecast", "TCS"]).unwrap();
        let Commands::Forecast { period, .. } = cli.command else {
            panic!("not forecast");
        };
        // 1mo is about 21 trading days and cmd_forecast needs 30.
        assert_eq!(period, "6mo");
    }

    #[test]
    fn crypto_fx_lang_and_quote_currency_flags_parse() {
        for args in [
            vec!["stockwise", "quote", "BTC", "-m", "crypto"],
            vec![
                "stockwise",
                "quote",
                "ETH",
                "-m",
                "crypto",
                "--quote-currency",
                "inr",
            ],
            vec!["stockwise", "quote", "USDINR", "-m", "fx"],
            vec!["stockwise", "quote", "USDINR", "-m", "forex"],
            vec!["stockwise", "markets", "--crypto", "--fx"],
            vec!["stockwise", "--lang", "hi", "dashboard"],
            vec!["stockwise", "portfolio", "--lang", "HI"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        assert!(
            Cli::try_parse_from(["stockwise", "quote", "BTC", "--quote-currency", "rupees"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["stockwise", "--lang", "fr", "quote", "TCS"]).is_err());
        let cli =
            Cli::try_parse_from(["stockwise", "quote", "BTC", "--quote-currency", "inr"]).unwrap();
        assert_eq!(cli.quote_currency, "INR");
    }

    #[test]
    fn json_mode_errors_are_json() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(wants_json(&v(&["stockwise", "quote", "TCS", "--json"])));
        assert!(wants_json(&v(&[
            "stockwise",
            "quote",
            "TCS",
            "--format",
            "json"
        ])));
        assert!(wants_json(&v(&[
            "stockwise",
            "quote",
            "--format=json",
            "TCS"
        ])));
        assert!(!wants_json(&v(&["stockwise", "quote", "TCS"])));
        assert!(!wants_json(&v(&["stockwise", "ask", "--", "--json"])));
        let out: serde_json::Value =
            serde_json::from_str(&error_json("No quote for ZZZ.NS\n", 1)).unwrap();
        assert_eq!(out["error"]["message"], "No quote for ZZZ.NS");
        assert_eq!(out["error"]["exit_code"], 1);
    }

    #[test]
    fn core_help_lists_existing_commands_and_points_to_help_all() {
        let cmd = Cli::command();
        for (group, names) in CORE_GROUPS {
            assert!(group_msg(group).is_some(), "`{group}` has no translation");
            for name in *names {
                assert!(
                    command_about(&cmd, name).is_some(),
                    "core help names `{name}`, which is not a command"
                );
            }
        }
        let core = grouped_help_template(&cmd, false);
        for name in [
            "today",
            "hot",
            "portfolio review",
            "picks review",
            "tax reconcile",
        ] {
            assert!(core.contains(name), "core help misses `{name}`");
        }
        assert!(core.contains("--help-all"));
        assert!(!core.contains("fibs"), "core help lists a niche command");
        let all = grouped_help_template(&cmd, true);
        assert!(all.contains("fibs") && !all.contains("Showing the core commands"));
    }

    #[test]
    fn help_template_translates_group_titles() {
        let template = grouped_help_template(&Cli::command(), true);
        // English unless set: tests never call i18n::set_lang.
        assert!(template.contains("Start here"));
        for (group, _) in GROUPS {
            let msg = group_msg(group).unwrap_or_else(|| panic!("`{group}` has no translation"));
            assert_eq!(msg.text(i18n::Lang::En), *group);
        }
        assert_eq!(group_title("Some new group"), "Some new group");
    }

    #[test]
    fn quote_requires_a_symbol() {
        assert!(Cli::try_parse_from(["stockwise", "quote"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "quote", "TCS"]).is_ok());
    }

    #[test]
    fn compare_requires_two_symbols() {
        assert!(Cli::try_parse_from(["stockwise", "compare", "AAPL"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "compare", "AAPL", "MSFT"]).is_ok());
    }

    #[test]
    fn bad_period_is_rejected_at_parse_time() {
        assert!(Cli::try_parse_from(["stockwise", "history", "TCS", "-p", "7x"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "history", "TCS", "-p", "6mo"]).is_ok());
    }

    /// Split a shell command line the way a user would type it: honour
    /// double quotes and stop at a pipe or redirect.
    fn shell_words(line: &str) -> Vec<String> {
        let (mut words, mut cur, mut quoted, mut has) = (Vec::new(), String::new(), false, false);
        for ch in line.chars() {
            match ch {
                '"' => {
                    quoted = !quoted;
                    has = true;
                }
                '|' | '>' if !quoted => break,
                c if c.is_whitespace() && !quoted => {
                    if has {
                        words.push(std::mem::take(&mut cur));
                        has = false;
                    }
                }
                c => {
                    cur.push(c);
                    has = true;
                }
            }
        }
        if has {
            words.push(cur);
        }
        words
    }

    #[test]
    fn architecture_doc_names_every_module() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        // docs/ is not in the crates.io package.
        let Ok(doc) = std::fs::read_to_string(root.join("docs/architecture.md")) else {
            return;
        };
        let mut missing = Vec::new();
        for dir in ["src", "src/commands"] {
            for e in std::fs::read_dir(root.join(dir)).unwrap() {
                let name = e.unwrap().file_name().to_string_lossy().to_string();
                if name.ends_with(".rs") && name != "testutil.rs" && !doc.contains(&name) {
                    missing.push(format!("{dir}/{name}"));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "add a line for each to docs/architecture.md: {missing:?}"
        );
    }

    /// Parse every `stockwise ...` code span in a Markdown file; returns how
    /// many were checked (0 when the file isn't there).
    fn check_doc_commands(file: &str) -> usize {
        // Read at run time: docs/ and skills/ are not in the crates.io package.
        let path = format!("{}/{}", env!("CARGO_MANIFEST_DIR"), file);
        let Ok(text) = std::fs::read_to_string(path) else {
            return 0;
        };
        let mut checked = 0;
        for span in text.split('`').skip(1).step_by(2) {
            // Skip prose placeholders such as `stockwise <command> --help`.
            if !span.starts_with("stockwise ") || span.contains('<') || span.contains('…') {
                continue;
            }
            let span = span.replace("\\|", "|");
            let args = shell_words(&span);
            if let Err(e) = Cli::try_parse_from(&args) {
                use clap::error::ErrorKind;
                if !matches!(e.kind(), ErrorKind::DisplayVersion | ErrorKind::DisplayHelp)
                    && parse_bare_symbol_invocation(&args, Market::In).is_none()
                {
                    panic!("{file}: `{span}` does not parse:\n{e}");
                }
            }
            checked += 1;
        }
        checked
    }

    #[test]
    fn cheatsheet_commands_parse() {
        run_on_large_stack(|| {
            let checked = check_doc_commands("docs/cheatsheet.md");
            assert!(
                checked == 0 || checked > 40,
                "only {checked} commands found in the cheatsheet"
            );
        });
    }

    /// Parse every `stockwise ...` line in the fenced `bash` blocks of a
    /// Markdown file, plus its code spans; returns how many were checked.
    fn check_doc_blocks(file: &str) -> usize {
        let path = format!("{}/{}", env!("CARGO_MANIFEST_DIR"), file);
        let Ok(text) = std::fs::read_to_string(path) else {
            return 0;
        };
        let mut checked = check_doc_commands(file);
        let mut in_bash = false;
        for line in text.lines() {
            if let Some(info) = line.strip_prefix("```") {
                in_bash = !in_bash && info.trim() == "bash";
                continue;
            }
            let line = line.trim();
            if !in_bash || !line.starts_with("stockwise ") {
                continue;
            }
            // Drop a trailing "# comment".
            let line = line.split(" #").next().unwrap_or(line);
            let args = shell_words(line);
            if let Err(e) = Cli::try_parse_from(&args) {
                use clap::error::ErrorKind;
                if !matches!(e.kind(), ErrorKind::DisplayVersion | ErrorKind::DisplayHelp)
                    && parse_bare_symbol_invocation(&args, Market::In).is_none()
                {
                    panic!("{file}: `{line}` does not parse:\n{e}");
                }
            }
            checked += 1;
        }
        checked
    }

    #[test]
    fn guide_commands_parse() {
        run_on_large_stack(|| {
            let mut checked = 0;
            for file in [
                "docs/quickstart.md",
                "docs/guides.md",
                "docs/guide-portfolio.md",
                "docs/guide-tax.md",
                "docs/guide-research.md",
                "docs/guide-rebalance.md",
                "docs/guide-networth.md",
                "docs/guide-mcp.md",
                "docs/guide-alerts.md",
                "docs/guide-practice.md",
                "docs/guide-scripting.md",
                "docs/guide-continuity.md",
                "docs/guide-actions.md",
                "docs/guide-daily.md",
                "docs/guide-picks.md",
                "docs/guide-equity-comp.md",
            ] {
                checked += check_doc_blocks(file);
            }
            assert!(
                checked == 0 || checked > 100,
                "only {checked} commands found in the guides"
            );
        });
    }

    /// Whether `needle` appears in `doc` as a whole word or flag (not inside
    /// a longer name: `--limit` does not count for `--lim`).
    fn mentions(doc: &str, needle: &str) -> bool {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        doc.match_indices(needle).any(|(i, _)| {
            let before = doc[..i].chars().next_back();
            let after = doc[i + needle.len()..].chars().next();
            !before.is_some_and(word) && !after.is_some_and(word)
        })
    }

    #[test]
    fn commands_reference_covers_every_command_and_flag() {
        run_on_large_stack(|| {
            // Packaging builds (nix, the crate tarball) ship without docs/.
            let Ok(doc) =
                std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/docs/commands.md"))
            else {
                return;
            };
            let mut missing = Vec::new();
            fn walk(cmd: &clap::Command, path: &str, doc: &str, missing: &mut Vec<String>) {
                for arg in cmd.get_arguments() {
                    if arg.is_hide_set() {
                        continue;
                    }
                    if let Some(long) = arg.get_long()
                        && !matches!(long, "help" | "version")
                        && !mentions(doc, &format!("--{long}"))
                    {
                        missing.push(format!("--{long} (stockwise {path})"));
                    }
                }
                for sub in cmd.get_subcommands() {
                    if sub.is_hide_set() || sub.get_name() == "help" {
                        continue;
                    }
                    let p = if path.is_empty() {
                        sub.get_name().to_string()
                    } else {
                        format!("{path} {}", sub.get_name())
                    };
                    if !mentions(doc, &p) {
                        missing.push(format!("command `{p}`"));
                    }
                    walk(sub, &p, doc, missing);
                }
            }
            walk(&build_cli(), "", &doc, &mut missing);
            missing.sort();
            missing.dedup();
            assert!(
                missing.is_empty(),
                "docs/commands.md does not mention:\n  {}",
                missing.join("\n  ")
            );
        });
    }

    #[test]
    fn agent_skill_commands_parse() {
        run_on_large_stack(|| {
            let checked = check_doc_commands("skills/stockwise/SKILL.md");
            assert!(
                checked == 0 || checked > 15,
                "only {checked} commands found in the Agent Skill"
            );
        });
    }

    #[test]
    fn legacy_positional_forms_still_parse() {
        run_on_large_stack(|| {
            for args in [
                vec!["stockwise", "portfolio", "add", "TCS", "10", "3500"],
                vec!["stockwise", "portfolio", "show"],
                vec!["stockwise", "watch", "add", "TCS", "INFY"],
                vec!["stockwise", "alert", "add", "TCS", "above", "4200"],
                vec!["stockwise", "alert", "add", "TCS", ">", "4200"],
                vec!["stockwise", "sim", "start", "100000", "2"],
                vec!["stockwise", "trade", "buy", "RELIANCE", "10"],
                vec!["stockwise", "trade", "limit", "RELIANCE", "10", "1300"],
                vec!["stockwise", "trade", "config"],
                vec!["stockwise", "trade", "holdings"],
                vec!["stockwise", "import", "zerodha", "holdings.csv"],
                vec!["stockwise", "tax", "india"],
                vec!["stockwise", "daemon", "intraday", "25000"],
                vec!["stockwise", "backtest", "TCS", "-s", "bb"],
                vec!["stockwise", "backtest", "TCS", "-s", "bollinger"],
                vec!["stockwise", "intraday", "50000", "1.5", "-s", "rsi"],
                vec!["stockwise", "sim", "start"],
                vec!["stockwise", "tax", "US"],
                vec!["stockwise", "tax", "India"],
                vec!["stockwise", "screen", "Growth"],
                vec!["stockwise", "history", "TCS", "-p", "ytd"],
                vec!["stockwise", "options", "TCS"],
                vec!["stockwise", "options", "AAPL", "-p", "3mo", "-m", "us"],
            ] {
                assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
            }
        });
    }

    #[test]
    fn paper_deployment_commands_parse() {
        run_on_large_stack(|| {
            let parse = |args: &[&str]| Cli::try_parse_from(args).map(|c| c.command);

            match parse(&[
                "stockwise",
                "backtest",
                "TCS",
                "-s",
                "rsi",
                "--deploy-paper",
                "rsi-tcs",
            ]) {
                Ok(Commands::Backtest(a)) => {
                    assert!(a.action.is_none());
                    assert_eq!(a.flags.deploy_paper.as_deref(), Some("rsi-tcs"));
                    let opts: commands::BacktestOpts = a.flags.into();
                    assert_eq!(opts.deploy_paper.as_deref(), Some("rsi-tcs"));
                }
                _ => panic!("backtest --deploy-paper should parse"),
            }
            match parse(&["stockwise", "backtest", "TCS"]) {
                Ok(Commands::Backtest(a)) => assert!(a.flags.deploy_paper.is_none()),
                _ => panic!("backtest TCS should parse"),
            }
            match parse(&[
                "stockwise",
                "backtest",
                "portfolio",
                "TCS",
                "INFY",
                "--deploy-paper",
                "pair",
            ]) {
                Ok(Commands::Backtest(a)) => match a.action {
                    Some(BacktestCmd::Portfolio { flags, .. }) => {
                        assert_eq!(flags.deploy_paper.as_deref(), Some("pair"));
                    }
                    _ => panic!("expected backtest portfolio"),
                },
                _ => panic!("backtest portfolio --deploy-paper should parse"),
            }
            assert!(parse(&["stockwise", "backtest", "TCS", "--deploy-paper"]).is_err());

            let deploy = |args: &[&str]| match parse(args) {
                Ok(Commands::Sim {
                    action: Some(SimCmd::Deploy { action }),
                }) => action,
                _ => panic!("{args:?} should parse as sim deploy"),
            };
            assert!(matches!(
                deploy(&["stockwise", "sim", "deploy", "list", "--json"]),
                DeployCmd::List { out } if out.json
            ));
            assert!(matches!(
                deploy(&["stockwise", "sim", "deploy", "ls"]),
                DeployCmd::List { .. }
            ));
            assert!(matches!(
                deploy(&["stockwise", "sim", "deploy", "show", "rsi-tcs"]),
                DeployCmd::Show { name, out } if name == "rsi-tcs" && !out.json
            ));
            assert!(matches!(
                deploy(&["stockwise", "sim", "deploy", "run"]),
                DeployCmd::Run { name: None, .. }
            ));
            assert!(matches!(
                deploy(&["stockwise", "sim", "deploy", "run", "rsi-tcs", "--json"]),
                DeployCmd::Run { name: Some(n), out } if n == "rsi-tcs" && out.json
            ));
            assert!(matches!(
                deploy(&["stockwise", "sim", "deploy", "stop", "rsi-tcs"]),
                DeployCmd::Stop { name } if name == "rsi-tcs"
            ));
            assert!(matches!(
                deploy(&["stockwise", "sim", "deploy", "remove", "rsi-tcs", "--yes"]),
                DeployCmd::Remove { name, yes: true } if name == "rsi-tcs"
            ));
            assert!(matches!(
                deploy(&["stockwise", "sim", "deploy", "rm", "x"]),
                DeployCmd::Remove { yes: false, .. }
            ));
            assert!(parse(&["stockwise", "sim", "deploy"]).is_err());
            assert!(parse(&["stockwise", "sim", "deploy", "show"]).is_err());
            assert!(parse(&["stockwise", "sim", "deploy", "stop"]).is_err());

            match parse(&["stockwise", "sim", "drift", "rsi-tcs", "--json"]) {
                Ok(Commands::Sim {
                    action: Some(SimCmd::Drift { name, out }),
                }) => assert_eq!((name.as_str(), out.json), ("rsi-tcs", true)),
                _ => panic!("sim drift NAME --json should parse"),
            }
            assert!(parse(&["stockwise", "sim", "drift"]).is_err());
        });
    }

    #[test]
    fn backtest_forms_parse() {
        run_on_large_stack(|| {
            let parse = |args: &[&str]| Cli::try_parse_from(args).map(|c| c.command);

            // The original single-symbol form still works.
            match parse(&["stockwise", "backtest", "TCS", "-s", "rsi"]) {
                Ok(Commands::Backtest(a)) => {
                    assert!(a.action.is_none());
                    assert_eq!(a.symbol.as_deref(), Some("TCS"));
                    assert_eq!(a.flags.strategy, "rsi");
                    assert_eq!(a.period, "2y");
                }
                _ => panic!("backtest TCS -s rsi should parse as a single-symbol backtest"),
            }
            assert!(parse(&["stockwise", "backtest"]).is_err());

            match parse(&[
                "stockwise",
                "backtest",
                "portfolio",
                "TCS",
                "INFY",
                "-s",
                "sma",
                "--weights",
                "0.6,0.4",
                "--rebalance",
                "monthly",
                "--json",
            ]) {
                Ok(Commands::Backtest(a)) => match a.action {
                    Some(BacktestCmd::Portfolio {
                        symbols,
                        weights,
                        flags,
                        ..
                    }) => {
                        assert_eq!(symbols, ["TCS", "INFY"]);
                        assert_eq!(weights, backtest::engine::Weights::Fixed(vec![0.6, 0.4]));
                        assert!(flags.out.json);
                    }
                    _ => panic!("expected backtest portfolio"),
                },
                _ => panic!("backtest portfolio should parse"),
            }
            assert!(parse(&["stockwise", "backtest", "portfolio"]).is_err());

            match parse(&[
                "stockwise",
                "backtest",
                "walkforward",
                "INFY",
                "--train",
                "1y",
                "--test",
                "3mo",
            ]) {
                Ok(Commands::Backtest(a)) => match a.action {
                    Some(BacktestCmd::Walkforward { train, test, .. }) => {
                        assert_eq!((train.bars(252.0), test.bars(252.0)), (252, 63));
                    }
                    _ => panic!("expected backtest walkforward"),
                },
                _ => panic!("backtest walkforward should parse"),
            }

            for args in [
                vec!["stockwise", "backtest", "strategies"],
                vec!["stockwise", "backtest", "strategies", "my.toml", "--json"],
                vec!["stockwise", "backtest", "wf", "TCS"],
                vec![
                    "stockwise",
                    "backtest",
                    "TCS",
                    "-s",
                    "file:my.toml",
                    "-P",
                    "oversold=25",
                ],
                vec![
                    "stockwise",
                    "backtest",
                    "TCS",
                    "--costs",
                    "in-intraday",
                    "--fill",
                    "close",
                ],
                vec![
                    "stockwise",
                    "backtest",
                    "TCS",
                    "--costs",
                    "none",
                    "--capital",
                    "50000",
                ],
                vec!["stockwise", "backtest", "TCS", "--brokerage", "20,0.03%"],
                vec!["stockwise", "backtest", "AAPL", "-m", "us", "--costs", "us"],
                vec!["stockwise", "backtest", "portfolio", "TCS", "INFY", "--csv"],
                vec!["stockwise", "backtest", "wf", "TCS", "--csv"],
            ] {
                assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
            }
            for args in [
                vec!["stockwise", "backtest", "TCS", "--costs", "zerodha"],
                vec!["stockwise", "backtest", "TCS", "--fill", "open"],
                vec!["stockwise", "backtest", "TCS", "--capital", "0"],
                vec!["stockwise", "backtest", "TCS", "--capital", "1e300"],
                vec!["stockwise", "backtest", "TCS", "--slippage-bps", "20000"],
                vec!["stockwise", "backtest", "TCS", "--slippage-bps", "-1"],
                vec!["stockwise", "backtest", "TCS", "--brokerage", "lots"],
                vec!["stockwise", "backtest", "TCS", "-P", "oversold"],
                vec![
                    "stockwise",
                    "backtest",
                    "walkforward",
                    "TCS",
                    "--train",
                    "1q",
                ],
                vec![
                    "stockwise",
                    "backtest",
                    "portfolio",
                    "A",
                    "B",
                    "--weights",
                    "x",
                ],
                vec!["stockwise", "backtest", "TCS", "portfolio"],
                vec!["stockwise", "backtest", "TCS", "--json", "--csv"],
            ] {
                assert!(Cli::try_parse_from(&args).is_err(), "{args:?} should fail");
            }
        });
    }

    /// #394: CPCV, universe runs, Monte Carlo, regime filters, cash sweep.
    #[test]
    fn backtest_engine_v2_flags_parse() {
        run_on_large_stack(|| {
            let parse = |args: &[&str]| Cli::try_parse_from(args).map(|c| c.command);

            match parse(&[
                "stockwise",
                "backtest",
                "TCS",
                "--monte-carlo",
                "--cash-sweep",
                "6.5",
                "--regime",
                "^NSEI: close > sma(200)",
                "--regime",
                "weekly: close > sma(10)",
            ]) {
                Ok(Commands::Backtest(a)) => {
                    let opts: commands::BacktestOpts = a.flags.into();
                    assert!(opts.monte_carlo);
                    assert_eq!(opts.cash_sweep_pct, Some(6.5));
                    assert_eq!(opts.regime.len(), 2);
                    assert_eq!(opts.regime[0].symbol.as_deref(), Some("^NSEI"));
                    assert_eq!(opts.regime[1].timeframe, backtest::rules::Timeframe::Weekly);
                }
                _ => panic!("backtest with the v2 flags should parse"),
            }
            match parse(&["stockwise", "backtest", "TCS"]) {
                Ok(Commands::Backtest(a)) => {
                    let opts: commands::BacktestOpts = a.flags.into();
                    assert!(!opts.monte_carlo && opts.regime.is_empty());
                    assert_eq!(opts.cash_sweep_pct, None);
                    assert!(a.universe.is_none());
                }
                _ => panic!("backtest TCS should parse"),
            }

            match parse(&[
                "stockwise",
                "backtest",
                "--universe",
                "nifty50",
                "-s",
                "sma",
            ]) {
                Ok(Commands::Backtest(a)) => {
                    assert!(a.action.is_none() && a.symbol.is_none());
                    assert_eq!(a.universe, Some(market::Universe::Nifty50));
                    assert_eq!(a.flags.strategy, "sma");
                }
                _ => panic!("backtest --universe should parse"),
            }

            match parse(&["stockwise", "backtest", "cpcv", "RELIANCE", "-p", "10y"]) {
                Ok(Commands::Backtest(a)) => match a.action {
                    Some(BacktestCmd::Cpcv {
                        symbol,
                        groups,
                        test_groups,
                        purge,
                        embargo,
                        period,
                        ..
                    }) => {
                        assert_eq!(symbol, "RELIANCE");
                        assert_eq!((groups, test_groups), (6, 2));
                        assert_eq!(purge, backtest::cpcv::DEFAULT_PURGE);
                        assert_eq!(embargo, None);
                        assert_eq!(period, "10y");
                    }
                    _ => panic!("expected backtest cpcv"),
                },
                _ => panic!("backtest cpcv should parse"),
            }
            match parse(&[
                "stockwise",
                "backtest",
                "cpcv",
                "TCS",
                "--groups",
                "10",
                "--test-groups",
                "3",
                "--purge",
                "0",
                "--embargo",
                "12",
                "--json",
            ]) {
                Ok(Commands::Backtest(a)) => match a.action {
                    Some(BacktestCmd::Cpcv {
                        groups,
                        test_groups,
                        purge,
                        embargo,
                        flags,
                        ..
                    }) => {
                        assert_eq!((groups, test_groups, purge), (10, 3, 0));
                        assert_eq!(embargo, Some(12));
                        assert!(flags.out.json);
                    }
                    _ => panic!("expected backtest cpcv"),
                },
                _ => panic!("backtest cpcv with settings should parse"),
            }

            for args in [
                // A symbol and a universe, or neither.
                vec!["stockwise", "backtest", "TCS", "--universe", "nifty50"],
                vec!["stockwise", "backtest", "--universe", "sensex"],
                vec!["stockwise", "backtest", "TCS", "--cash-sweep", "100"],
                vec!["stockwise", "backtest", "TCS", "--cash-sweep", "-1"],
                vec!["stockwise", "backtest", "TCS", "--regime", "close >"],
                vec!["stockwise", "backtest", "TCS", "--regime", "A B: close > 1"],
                vec!["stockwise", "backtest", "cpcv"],
                vec!["stockwise", "backtest", "cpcv", "TCS", "--groups", "1"],
                vec!["stockwise", "backtest", "cpcv", "TCS", "--test-groups", "0"],
            ] {
                assert!(Cli::try_parse_from(&args).is_err(), "{args:?} should fail");
            }
        });
    }

    #[test]
    fn bots_and_alerts_forms_parse() {
        for args in [
            vec!["stockwise", "sim", "settle"],
            vec!["stockwise", "sim", "settle", "--now"],
            vec!["stockwise", "alert", "watch"],
            vec!["stockwise", "alert", "watch", "--interval", "30", "--once"],
            vec!["stockwise", "notify"],
            vec!["stockwise", "notify", "test"],
            vec!["stockwise", "-m", "us", "daemon", "intraday", "5000"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        // Faster than every 10 seconds would hammer Yahoo.
        assert!(Cli::try_parse_from(["stockwise", "alert", "watch", "--interval", "5"]).is_err());
    }

    #[test]
    fn practice_commands_parse() {
        for args in [
            vec!["stockwise", "sim", "replay", "list", "--json"],
            vec!["stockwise", "sim", "replay", "scenarios"],
            vec!["stockwise", "sim", "replay", "start", "covid-crash-2020"],
            vec![
                "stockwise",
                "sim",
                "replay",
                "start",
                "file:my.toml",
                "--capital",
                "50000",
            ],
            vec![
                "stockwise",
                "sim",
                "replay",
                "start",
                "--from",
                "2022-01-03",
                "--to",
                "2022-06-30",
                "--symbols",
                "TCS,INFY",
                "--costs",
                "none",
                "--json",
            ],
            vec!["stockwise", "sim", "replay", "next"],
            vec!["stockwise", "sim", "replay", "next", "5", "--json"],
            vec![
                "stockwise",
                "sim",
                "replay",
                "buy",
                "TCS",
                "10",
                "--stop",
                "3200",
                "--target",
                "3900",
            ],
            vec!["stockwise", "sim", "replay", "sell", "TCS"],
            vec!["stockwise", "sim", "replay", "sell", "TCS", "5", "--json"],
            vec!["stockwise", "sim", "replay", "cancel"],
            vec!["stockwise", "sim", "replay", "cancel", "3"],
            vec!["stockwise", "sim", "replay", "set", "TCS", "--stop", "3300"],
            vec!["stockwise", "sim", "replay", "status", "--json"],
            vec![
                "stockwise",
                "sim",
                "replay",
                "chart",
                "index",
                "--days",
                "30",
            ],
            vec!["stockwise", "sim", "replay", "end", "--json"],
            vec!["stockwise", "sim", "challenge", "list"],
            vec![
                "stockwise",
                "sim",
                "challenge",
                "start",
                "steady-hands",
                "--json",
            ],
            vec!["stockwise", "sim", "challenge", "status"],
            vec!["stockwise", "sim", "challenge", "end", "--json"],
            vec!["stockwise", "sim", "profile", "--json"],
            vec!["stockwise", "sim", "card"],
            vec!["stockwise", "sim", "card", "--svg", "card.svg", "--text"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        for args in [
            vec!["stockwise", "sim", "replay", "start"],
            vec![
                "stockwise",
                "sim",
                "replay",
                "start",
                "covid-crash-2020",
                "--from",
                "2020-01-01",
                "--to",
                "2020-02-01",
            ],
            vec![
                "stockwise",
                "sim",
                "replay",
                "start",
                "--from",
                "2022-01-03",
            ],
            vec![
                "stockwise",
                "sim",
                "replay",
                "start",
                "--from",
                "03/01/2022",
                "--to",
                "2022-06-30",
            ],
            vec![
                "stockwise",
                "sim",
                "replay",
                "start",
                "x",
                "--costs",
                "free",
            ],
            vec!["stockwise", "sim", "replay", "next", "0"],
            vec!["stockwise", "sim", "replay", "buy", "TCS"],
            vec!["stockwise", "sim", "replay", "buy", "TCS", "0"],
            vec![
                "stockwise",
                "sim",
                "replay",
                "buy",
                "TCS",
                "5",
                "--stop",
                "-1",
            ],
            vec![
                "stockwise",
                "sim",
                "replay",
                "sell",
                "TCS",
                "5",
                "--stop",
                "100",
            ],
            vec!["stockwise", "sim", "challenge", "start"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?} should fail");
        }
    }

    #[test]
    fn technical_alerts_and_calendar_parse() {
        for args in [
            vec!["stockwise", "alert", "add", "INFY", "rsi-below", "30"],
            vec![
                "stockwise",
                "alert",
                "add",
                "INFY",
                "RSI-ABOVE",
                "70",
                "--period",
                "9",
            ],
            vec!["stockwise", "alert", "add", "TCS", "cross-above-sma", "200"],
            vec!["stockwise", "alert", "add", "TCS", "cross-below-ema", "20"],
            vec![
                "stockwise",
                "-m",
                "us",
                "alert",
                "add",
                "AAPL",
                "breakout-high",
                "52",
            ],
            vec!["stockwise", "alert", "add", "TCS", "breakdown-low", "20"],
            vec!["stockwise", "alert", "add", "TCS", "change-above", "3"],
            vec!["stockwise", "alert", "add", "TCS", "change-below", "-3"],
            vec!["stockwise", "alert", "add", "TCS", "volume-spike", "2.5"],
            vec!["stockwise", "alert", "add", "TCS", "results-in", "7"],
            vec!["stockwise", "calendar"],
            vec!["stockwise", "calendar", "--days", "14", "--holdings"],
            vec![
                "stockwise",
                "calendar",
                "--holdings",
                "--portfolio",
                "long-term",
            ],
            vec!["stockwise", "calendar", "--watchlist", "--json"],
            vec!["stockwise", "calendar", "TCS", "INFY", "--csv"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        for args in [
            vec!["stockwise", "alert", "add", "TCS", "sideways", "3"],
            vec![
                "stockwise",
                "alert",
                "add",
                "TCS",
                "rsi-below",
                "30",
                "--period",
                "1",
            ],
            vec!["stockwise", "calendar", "--days", "0"],
            vec!["stockwise", "calendar", "--holdings", "--watchlist"],
            vec!["stockwise", "calendar", "TCS", "--holdings"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "{args:?} should fail");
        }
    }

    #[test]
    fn every_cli_alert_condition_is_a_stored_condition() {
        for v in AlertWhen::value_variants() {
            let name = value_name(*v);
            assert!(
                alerts::AlertCondition::parse(&name).is_some(),
                "{name} has no AlertCondition"
            );
        }
        assert_eq!(
            AlertWhen::value_variants().len(),
            alerts::AlertCondition::ALL.len()
        );
    }

    #[test]
    fn portfolio_lot_commands_parse() {
        for args in [
            vec![
                "stockwise",
                "portfolio",
                "add",
                "TCS",
                "10",
                "3500",
                "--date",
                "2023-04-12",
            ],
            vec!["stockwise", "portfolio", "sell", "TCS", "5"],
            vec!["stockwise", "portfolio", "sell", "TCS", "5", "--preview"],
            vec![
                "stockwise",
                "portfolio",
                "sell",
                "TCS",
                "5",
                "3900",
                "--dry-run",
            ],
            vec![
                "stockwise",
                "portfolio",
                "sell",
                "TCS",
                "5",
                "3900",
                "--date",
                "2024-01-02",
            ],
            vec!["stockwise", "portfolio", "lots", "TCS"],
            vec![
                "stockwise",
                "portfolio",
                "lots",
                "TCS",
                "--lot",
                "1",
                "--date",
                "2022-01-03",
            ],
            vec![
                "stockwise",
                "portfolio",
                "lots",
                "TCS",
                "--lot",
                "2",
                "--qty",
                "10",
                "--price",
                "3400",
            ],
            vec![
                "stockwise",
                "portfolio",
                "lots",
                "TCS",
                "--lot",
                "1",
                "--date",
                "2022-01-03",
                "--qty",
                "4",
            ],
            vec![
                "stockwise",
                "portfolio",
                "lots",
                "TCS",
                "--lot",
                "3",
                "--delete",
            ],
            vec!["stockwise", "portfolio", "lots", "TCS", "--undo-sale", "1"],
            vec!["stockwise", "portfolio", "remove", "TCS", "--yes"],
            vec!["stockwise", "portfolio", "restore"],
            vec!["stockwise", "portfolio", "restore", "2"],
            vec!["stockwise", "portfolio", "restore", "--json"],
            vec!["stockwise", "portfolio", "restore", "--csv"],
            vec!["stockwise", "portfolio", "actions"],
            vec!["stockwise", "portfolio", "actions", "RELIANCE", "--apply"],
            vec!["stockwise", "portfolio", "list"],
            vec!["stockwise", "portfolio", "--base", "usd"],
            vec!["stockwise", "portfolio", "show", "--base", "INR"],
            vec!["stockwise", "portfolio", "xray"],
            vec!["stockwise", "portfolio", "x-ray", "--json"],
            vec!["stockwise", "--portfolio", "long-term", "portfolio"],
            vec!["stockwise", "tax", "in", "--portfolio", "us"],
            vec!["stockwise", "import", "csv", "tradebook.csv", "--replace"],
            vec!["stockwise", "import", "kite", "h.xlsx", "--sheet", "Equity"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        // --lot needs a change, a change needs --lot, and --delete changes nothing else.
        for bad in [
            vec!["stockwise", "portfolio", "lots", "TCS", "--lot", "1"],
            vec!["stockwise", "portfolio", "lots", "TCS", "--qty", "5"],
            vec!["stockwise", "portfolio", "lots", "TCS", "--delete"],
            vec![
                "stockwise",
                "portfolio",
                "lots",
                "TCS",
                "--lot",
                "1",
                "--delete",
                "--qty",
                "2",
            ],
            vec![
                "stockwise",
                "portfolio",
                "lots",
                "TCS",
                "--lot",
                "1",
                "--qty",
                "2",
                "--undo-sale",
                "1",
            ],
        ] {
            assert!(
                Cli::try_parse_from(&bad).is_err(),
                "{bad:?} should not parse"
            );
        }
        assert!(Cli::try_parse_from(["stockwise", "portfolio", "--base", "eur"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "portfolio", "--base", "euro"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "--portfolio", "../x", "portfolio"]).is_err());
    }

    #[test]
    fn planning_commands_parse() {
        for args in [
            vec!["stockwise", "tax", "export"],
            vec![
                "stockwise",
                "tax",
                "export",
                "in",
                "--fy",
                "2025-26",
                "--out",
                "cg.csv",
            ],
            vec!["stockwise", "tax", "export", "us", "--fy", "2025", "--json"],
            vec![
                "stockwise",
                "tax",
                "export",
                "India",
                "--portfolio",
                "long-term",
            ],
            vec!["stockwise", "portfolio", "benchmark"],
            vec![
                "stockwise",
                "portfolio",
                "benchmark",
                "SENSEX",
                "-p",
                "2y",
                "--json",
            ],
            vec![
                "stockwise",
                "p",
                "benchmark",
                "SP500",
                "--base",
                "inr",
                "--csv",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "1cr",
                "--years",
                "15",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "50L",
                "--years",
                "10",
                "--return",
                "11.5",
                "--step-up",
                "10",
                "--savings",
                "2L",
                "--json",
            ],
            vec![
                "stockwise",
                "goal",
                "retire",
                "--monthly-expense",
                "80000",
                "--years-to-retire",
                "20",
                "--years-in-retirement",
                "30",
                "--inflation",
                "6",
                "--return-pre",
                "12",
                "--return-post",
                "7",
            ],
            vec![
                "stockwise",
                "goal",
                "education",
                "--cost",
                "25L",
                "--years",
                "10",
                "--inflation",
                "8",
                "--json",
            ],
            vec!["stockwise", "goal"],
            vec!["stockwise", "goal", "list", "--json"],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "10L",
                "--months",
                "9",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "10L",
                "--horizon",
                "18mo",
                "--json",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "50L",
                "--by",
                "2031-06",
                "--inflation",
                "6",
                "--net",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "50L",
                "--years",
                "10",
                "--tax",
                "equity",
                "--slab",
                "30",
                "--exit-load",
                "1",
                "--glide-path",
                "--from-portfolio",
            ],
            vec![
                "stockwise",
                "goal",
                "retire",
                "--monthly-expense",
                "80k",
                "--years-to-retire",
                "20",
                "--years-in-retirement",
                "30",
                "--monthly-income",
                "20k",
                "--buffer-years",
                "5",
                "--legacy",
                "50L",
            ],
            vec![
                "stockwise",
                "goal",
                "swp",
                "--corpus",
                "1cr",
                "--withdrawal",
                "50k",
            ],
            vec![
                "stockwise",
                "goal",
                "emergency",
                "--monthly-expense",
                "60k",
                "--horizon",
                "12mo",
            ],
            vec![
                "stockwise",
                "goal",
                "prepay",
                "--principal",
                "50L",
                "--loan-rate",
                "9",
                "--remaining-months",
                "240",
                "--extra",
                "10k",
            ],
            vec![
                "stockwise",
                "goal",
                "add",
                "house",
                "--target",
                "50L",
                "--by",
                "2031-06",
                "--holdings",
                "MF:122639,NIFTYBEES",
            ],
            vec!["stockwise", "goal", "show", "house"],
            vec!["stockwise", "goal", "remove", "house"],
            vec!["stockwise", "profile"],
            vec!["stockwise", "profile", "show", "--json"],
            vec!["stockwise", "profile", "set", "passive"],
            vec!["stockwise", "profile", "set", "active", "--risk", "high"],
            vec!["stockwise", "profile", "set", "ultra", "--tax-slab", "30"],
            vec!["stockwise", "profile", "reset"],
            vec![
                "stockwise",
                "stoploss",
                "TCS",
                "--capital",
                "50000",
                "--risk-pct",
                "1.5",
            ],
        ] {
            assert!(parses(&args), "{args:?} should parse");
        }
        for args in [
            vec!["stockwise", "goal", "sip", "--target", "1cr"],
            vec!["stockwise", "tax"],
            vec!["stockwise", "tax", "export", "de"],
            vec!["stockwise", "tax", "export", "in", "--csv"],
            vec!["stockwise", "portfolio", "benchmark", "-p", "5d"],
            vec!["stockwise", "portfolio", "--json", "benchmark"],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "1cr",
                "--years",
                "5",
                "--months",
                "6",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "1cr",
                "--years",
                "5",
                "--by",
                "2031-06",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "1cr",
                "--months",
                "0",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "1cr",
                "--horizon",
                "5w",
            ],
            vec!["stockwise", "goal", "swp", "--withdrawal", "50k"],
            vec![
                "stockwise",
                "goal",
                "prepay",
                "--principal",
                "50L",
                "--loan-rate",
                "9",
                "--remaining-months",
                "240",
            ],
            vec!["stockwise", "goal", "add", "house", "--target", "50L"],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "lots",
                "--years",
                "15",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "1cr",
                "--years",
                "0",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "1cr",
                "--years",
                "15",
                "--return",
                "80",
            ],
            vec![
                "stockwise",
                "goal",
                "sip",
                "--target",
                "1cr",
                "--years",
                "15",
                "--csv",
            ],
        ] {
            assert!(!parses(&args), "{args:?} should be rejected");
        }

        let cli = Cli::try_parse_from([
            "stockwise",
            "goal",
            "sip",
            "--target",
            "1cr",
            "--years",
            "15",
        ])
        .unwrap();
        let Commands::Goal {
            action:
                Some(GoalCmd::Sip {
                    target,
                    horizon,
                    return_pct,
                    sip,
                    ..
                }),
        } = cli.command
        else {
            panic!("expected goal sip");
        };
        assert_eq!((target, horizon.years, return_pct), (1e7, Some(15), None));
        assert_eq!(horizon.months().unwrap(), 180);
        assert_eq!(sip.step_up, 0.0);
        assert!(sip.savings.is_none() && !sip.out.json);

        let cli = Cli::try_parse_from(["stockwise", "tax", "export", "--fy", "2025-26"]).unwrap();
        let Commands::Tax {
            action: Some(TaxCmd::Export { country, fy, .. }),
            ..
        } = cli.command
        else {
            panic!("expected tax export");
        };
        assert!(country.is_none());
        assert_eq!(fy.as_deref(), Some("2025-26"));

        let cli = Cli::try_parse_from(["stockwise", "tax", "advance"]).unwrap();
        let Commands::Tax {
            action:
                Some(TaxCmd::Advance {
                    fy,
                    paid,
                    json,
                    record,
                    slab,
                }),
            country,
            ..
        } = cli.command
        else {
            panic!("expected tax advance");
        };
        assert!(country.is_none() && fy.is_none() && paid.is_empty() && !json);
        assert!(!record && slab.is_none());

        let cli = Cli::try_parse_from([
            "stockwise",
            "tax",
            "reconcile",
            "pnl.xlsx",
            "--broker",
            "zerodha",
        ])
        .unwrap();
        let Commands::Tax {
            action: Some(TaxCmd::Reconcile { file, broker, .. }),
            ..
        } = cli.command
        else {
            panic!("expected tax reconcile");
        };
        assert_eq!(file, std::path::PathBuf::from("pnl.xlsx"));
        assert_eq!(broker, Some(crate::tax_reconcile::Broker::Zerodha));

        let cli = Cli::try_parse_from(["stockwise", "tax", "income", "--fy", "2026-27", "--csv"])
            .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Tax {
                action: Some(TaxCmd::Income {
                    format: TableOutput { csv: true, .. },
                    ..
                }),
                ..
            }
        ));
        let cli = Cli::try_parse_from(["stockwise", "tax", "foreign", "--year", "2025"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Tax {
                action: Some(TaxCmd::Foreign {
                    year: Some(2025),
                    ..
                }),
                ..
            }
        ));
        let cli = Cli::try_parse_from([
            "stockwise",
            "tax",
            "export",
            "in",
            "--audit-pack",
            "audit",
            "--fy",
            "2026-27",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Tax {
                action: Some(TaxCmd::Export {
                    audit_pack: Some(_),
                    ..
                }),
                ..
            }
        ));
        let cli =
            Cli::try_parse_from(["stockwise", "tax", "export", "in", "--schedule", "os"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Tax {
                action: Some(TaxCmd::Export {
                    schedule: commands::ExportSchedule::Os,
                    ..
                }),
                ..
            }
        ));
        assert!(
            Cli::try_parse_from([
                "stockwise",
                "tax",
                "export",
                "in",
                "--audit-pack",
                "a",
                "--json"
            ])
            .is_err()
        );
        let cli =
            Cli::try_parse_from(["stockwise", "tax", "reconcile", "pnl.csv", "--csv"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Tax {
                action: Some(TaxCmd::Reconcile {
                    format: TableOutput { csv: true, .. },
                    ..
                }),
                ..
            }
        ));

        let cli = Cli::try_parse_from([
            "stockwise",
            "tax",
            "advance",
            "--fy",
            "2025-26",
            "--paid",
            "25000",
            "--json",
        ])
        .unwrap();
        let Commands::Tax {
            action: Some(TaxCmd::Advance { fy, paid, json, .. }),
            ..
        } = cli.command
        else {
            panic!("expected tax advance with flags");
        };
        assert_eq!(fy.as_deref(), Some("2025-26"));
        assert_eq!(paid, vec!["25000".to_string()]);
        assert!(json);
    }

    #[test]
    fn portfolio_name_flag_is_normalized() {
        let cli = Cli::try_parse_from(["stockwise", "--portfolio", "Long-Term", "doctor"]).unwrap();
        assert_eq!(cli.portfolio.as_deref(), Some("long-term"));
    }

    #[test]
    fn interface_flags_parse() {
        assert!(Cli::try_parse_from(["stockwise", "tui"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "tui", "-i", "60"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "tui", "-i", "1"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "serve"]).is_ok());
        assert!(Cli::try_parse_from(["stockwise", "serve", "--open"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "stockwise",
                "serve",
                "--bind",
                "0.0.0.0:9000",
                "--allow-remote"
            ])
            .is_ok()
        );
    }

    #[test]
    fn typos_in_actions_are_rejected() {
        assert!(Cli::try_parse_from(["stockwise", "portfolio", "ad", "TCS", "1", "1"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "screen", "growht"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "trade", "by", "TCS", "1"]).is_err());
    }

    #[test]
    fn bare_symbol_accepts_a_portfolio() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let got = parse_bare_symbol_invocation(
            &a(&["stockwise", "--portfolio", "us-tech", "NVDA"]),
            Market::In,
        );
        assert_eq!(got.map(|(s, _, _)| s).as_deref(), Some("NVDA"));
        let got = parse_bare_symbol_invocation(
            &a(&["stockwise", "NVDA", "--portfolio=us-tech"]),
            Market::In,
        );
        assert_eq!(got.map(|(s, _, _)| s).as_deref(), Some("NVDA"));
        assert!(
            parse_bare_symbol_invocation(
                &a(&["stockwise", "--portfolio", "bad name!", "NVDA"]),
                Market::In
            )
            .is_none()
        );
    }

    #[test]
    fn command_symbols_reach_nested_commands_and_know_their_slot() {
        let argv = |a: &[&str]| -> (Vec<String>, clap::ArgMatches) {
            let v: Vec<String> = a.iter().map(|s| s.to_string()).collect();
            let m = Cli::command().try_get_matches_from(&v).unwrap();
            (v, m)
        };
        let (v, m) = argv(&["stockwise", "options", "chain", "US0378331005"]);
        let found = command_symbols(&m, &v);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "US0378331005");
        assert_eq!(v[found[0].1.unwrap()], "US0378331005");
        // An option value with the same text is not the symbol's slot.
        let (v, m) = argv(&["stockwise", "sip", "--period", "5y", "NVDA", "1000"]);
        let found = command_symbols(&m, &v);
        assert_eq!(found[0].0, "NVDA");
        assert_eq!(found[0].1, Some(4));
        assert_eq!(v[4], "NVDA");
        let (v, m) = argv(&["stockwise", "quote", "AAPL", "MSFT"]);
        let found = command_symbols(&m, &v);
        let slots: Vec<&str> = found.iter().map(|(_, i)| v[i.unwrap()].as_str()).collect();
        assert_eq!(slots, ["AAPL", "MSFT"]);
        // Global options before the command shift every slot.
        let (v, m) = argv(&[
            "stockwise",
            "--portfolio",
            "isa",
            "options",
            "chain",
            "NVDA",
        ]);
        let found = command_symbols(&m, &v);
        assert_eq!(found[0].1, Some(5));
        // A global option whose value spells the command is not the command,
        // and an option value with the symbol's text is not the symbol.
        let (v, m) = argv(&[
            "stockwise",
            "--portfolio",
            "sip",
            "sip",
            "--period",
            "5y",
            "NVDA",
            "1000",
        ]);
        let found = command_symbols(&m, &v);
        assert_eq!(found[0].1, Some(6));
        let (v, m) = argv(&[
            "stockwise",
            "--portfolio",
            "backtest",
            "backtest",
            "-s",
            "US0378331005",
            "US0378331005",
        ]);
        let found = command_symbols(&m, &v);
        assert_eq!(found[0].0, "US0378331005");
        assert_eq!(found[0].1, Some(6), "{found:?}");
        // Attached option values take one slot (clap counts two).
        let (v, m) = argv(&["stockwise", "--portfolio=isa", "quote", "US0378331005"]);
        let found = command_symbols(&m, &v);
        assert_eq!(found[0].1, Some(3), "{found:?}");
        let (v, m) = argv(&[
            "stockwise",
            "--portfolio=isa",
            "options",
            "chain",
            "--expiry=2026-12-31",
            "NVDA",
        ]);
        let found = command_symbols(&m, &v);
        assert_eq!(found[0].1, Some(5), "{found:?}");
        // Option-backed lists: delimited and attached forms.
        let (v, m) = argv(&[
            "stockwise",
            "sim",
            "replay",
            "start",
            "--from",
            "2022-01-03",
            "--to",
            "2022-06-30",
            "--symbols",
            "US0378331005,US5949181045",
        ]);
        let found = command_symbols(&m, &v);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|(_, at)| *at == Some(9)), "{found:?}");
        let (v, m) = argv(&[
            "stockwise",
            "sim",
            "replay",
            "start",
            "--from",
            "2022-01-03",
            "--to",
            "2022-06-30",
            "--symbols=NVDA,US0378331005",
        ]);
        let found = command_symbols(&m, &v);
        assert_eq!(found[1], ("US0378331005".to_string(), Some(8)));
        assert_eq!(
            replace_symbol(&v[8], "US0378331005", "AAPL").as_deref(),
            Some("--symbols=NVDA,AAPL")
        );
        assert_eq!(replace_symbol("2022-01-03", "US0378331005", "AAPL"), None);
        // A repeated symbol in separate values: one slot each.
        let (v, m) = argv(&[
            "stockwise",
            "sim",
            "replay",
            "start",
            "--from",
            "2022-01-03",
            "--to",
            "2022-06-30",
            "--symbols",
            "US0378331005",
            "US0378331005",
        ]);
        let found = command_symbols(&m, &v);
        let slots: Vec<_> = found.iter().map(|(_, at)| *at).collect();
        assert_eq!(slots, [Some(9), Some(10)], "{found:?}");
        let (_, m) = argv(&["stockwise", "doctor"]);
        assert!(command_symbols(&m, &[]).is_empty());
    }

    fn parses(args: &[&str]) -> bool {
        Cli::try_parse_from(args).is_ok()
    }

    #[test]
    fn screen_takes_a_preset_or_a_query_with_sort_and_limit() {
        use screen_query::{Field, Sort, Spec};
        let screen = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Commands::Screen {
                screen,
                sort,
                limit,
                fields,
                ..
            } => (screen, sort, limit, fields),
            _ => panic!("not screen"),
        };
        let (spec, sort, limit, fields) = screen(&[
            "stockwise",
            "screen",
            "roce > 20 and pe < 25 and mcap > 5000",
            "--universe",
            "nifty500",
            "--sort",
            "roce:desc",
            "--limit",
            "10",
        ]);
        match spec {
            Some(Spec::Query(q)) => {
                assert_eq!(q.fields(), &[Field::Roce, Field::Pe, Field::Mcap]);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            sort,
            Some(Sort {
                field: Field::Roce,
                descending: true
            })
        );
        assert_eq!((limit, fields), (Some(10), false));
        // A preset keeps working, any case, and takes --sort and --limit too.
        let (spec, sort, limit, _) = screen(&[
            "stockwise",
            "screen",
            "Growth",
            "--sort",
            "pe:asc",
            "--limit",
            "5",
        ]);
        assert!(matches!(spec, Some(Spec::Preset("growth"))));
        assert_eq!(
            sort.map(|s| (s.field, s.descending)),
            Some((Field::Pe, false))
        );
        assert_eq!(limit, Some(5));
        let (spec, sort, limit, fields) = screen(&["stockwise", "screen", "--fields"]);
        assert!(spec.is_none() && sort.is_none() && limit.is_none() && fields);

        for args in [
            vec!["stockwise", "screen", "dividend"],
            vec!["stockwise", "screen", "above_200dma", "--csv"],
            vec!["stockwise", "screen", "not (pe < 10 or pb < 1)", "--json"],
            vec!["stockwise", "screen", "--fields", "--json"],
            vec!["stockwise", "screen", "--fields", "--csv"],
            vec!["stockwise", "screen", "pe < 15", "--sort", "dividend_yield"],
            vec![
                "stockwise",
                "screen",
                "momentum",
                "--cap",
                "small",
                "--limit",
                "3",
            ],
        ] {
            assert!(parses(&args), "{args:?}");
        }
        for args in [
            vec!["stockwise", "screen"],
            vec!["stockwise", "screen", "--fields", "growth"],
            vec!["stockwise", "screen", "--fields", "--sort", "pe"],
            vec!["stockwise", "screen", "growth", "--limit", "0"],
            vec!["stockwise", "screen", "growth", "--limit", "many"],
            vec!["stockwise", "screen", "growth", "--sort", "roc:desc"],
            vec!["stockwise", "screen", "growth", "--sort", "pe:up"],
            vec!["stockwise", "screen", "roc > 20"],
            vec!["stockwise", "screen", "pe < 25 and"],
        ] {
            assert!(!parses(&args), "{args:?} should fail");
        }
        // The error points at the bad token and suggests the field.
        let e = Cli::try_parse_from(["stockwise", "screen", "pe < 25 and roc > 20"])
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("unknown field `roc` at column 13"), "{e}");
        assert!(e.contains("did you mean `roce`?"), "{e}");
        assert!(e.contains("\n              ^^^"), "{e}");
        let e = Cli::try_parse_from(["stockwise", "screen", "growht"])
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("did you mean `growth`?"), "{e}");
    }

    #[test]
    fn screen_takes_framework_presets_and_a_ranking() {
        use screen_query::{Framework, Spec};
        let screen = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Commands::Screen {
                screen, sort, rank, ..
            } => (screen, sort, rank),
            _ => panic!("not screen"),
        };
        let (spec, sort, rank) = screen(&["stockwise", "screen", "Magic-Formula", "--limit", "20"]);
        match spec {
            Some(Spec::Builtin { preset, .. }) => {
                assert_eq!(preset.name, "magic-formula");
                assert_eq!(preset.rank, Some(Framework::MagicFormula));
            }
            other => panic!("{other:?}"),
        }
        assert!(sort.is_none() && rank.is_none());
        let (spec, _, rank) = screen(&[
            "stockwise",
            "screen",
            "roce > 15 and pe > 0",
            "--rank",
            "quality-value",
        ]);
        assert!(matches!(spec, Some(Spec::Query(_))));
        assert_eq!(rank, Some(Framework::QualityValue));
        for args in [
            vec!["stockwise", "screen", "golden-cross", "--cap", "large"],
            vec![
                "stockwise",
                "screen",
                "52w-breakout",
                "--universe",
                "nifty500",
            ],
            vec!["stockwise", "screen", "piotroski >= 8", "--json"],
            vec!["stockwise", "screen", "garp", "--csv"],
            vec!["stockwise", "screen", "coffee-can", "--sort", "roce_min_3y"],
            vec!["stockwise", "screen", "pe > 0", "--rank", "MAGIC-FORMULA"],
            vec!["stockwise", "screen", "nr7 and not inside_bar"],
        ] {
            assert!(parses(&args), "{args:?}");
        }
        for args in [
            vec!["stockwise", "screen", "pe > 0", "--rank", "graham"],
            vec![
                "stockwise",
                "screen",
                "pe > 0",
                "--rank",
                "magic-formula",
                "--sort",
                "pe",
            ],
            vec!["stockwise", "screen", "--fields", "--rank", "magic-formula"],
            vec!["stockwise", "screen", "golden_cross > 1"],
        ] {
            assert!(!parses(&args), "{args:?} should fail");
        }
    }

    #[test]
    fn scans_take_an_nse_universe() {
        for args in [
            vec!["stockwise", "movers", "--universe", "nifty50"],
            vec!["stockwise", "movers", "--universe", "NIFTY100", "--json"],
            vec!["stockwise", "heatmap", "--universe", "banknifty"],
            vec!["stockwise", "heatmap"],
            vec!["stockwise", "screen", "momentum", "--universe", "next50"],
            vec![
                "stockwise",
                "screen",
                "bluechip",
                "--universe",
                "niftyit",
                "--csv",
            ],
        ] {
            assert!(parses(&args), "{:?}", args);
        }
        assert!(!parses(&["stockwise", "movers", "--universe", "sensex"]));
        assert!(parses(&[
            "stockwise",
            "picks",
            "--cap",
            "large",
            "--top",
            "30",
            "--json"
        ]));
        assert!(parses(&[
            "stockwise",
            "portfolio",
            "analyze",
            "--csv",
            "--groups"
        ]));
        assert!(!parses(&["stockwise", "portfolio", "analyze", "--groups"]));
        assert!(parses(&[
            "stockwise",
            "portfolio",
            "dash",
            "--quick",
            "--json"
        ]));
        for whole in ["bse", "all", "BSEALL"] {
            assert!(
                parses(&["stockwise", "picks", "--universe", whole]),
                "{whole}"
            );
        }
        match Cli::try_parse_from(["stockwise", "movers", "--universe", "banknifty"])
            .unwrap()
            .command
        {
            Commands::Movers { universe, .. } => {
                assert_eq!(universe, Some(market::Universe::BankNifty))
            }
            _ => panic!("expected movers"),
        }
    }

    #[test]
    fn json_and_csv_flags_parse_where_supported() {
        for args in [
            vec!["stockwise", "quote", "TCS", "--csv"],
            vec!["stockwise", "portfolio", "--json"],
            vec!["stockwise", "portfolio", "--csv"],
            vec!["stockwise", "portfolio", "show", "--csv"],
            vec!["stockwise", "p", "show", "--json"],
            vec!["stockwise", "portfolio", "--base", "usd", "--json"],
            vec!["stockwise", "watch", "--csv"],
            vec!["stockwise", "watch", "show", "--json"],
            vec!["stockwise", "alert", "--json"],
            vec!["stockwise", "alert", "list", "--csv"],
            vec!["stockwise", "alert", "check", "--json"],
            vec!["stockwise", "technical", "TCS", "--json"],
            vec!["stockwise", "history", "TCS", "-p", "6mo", "--csv"],
            vec!["stockwise", "risk", "TCS", "--json"],
            vec!["stockwise", "backtest", "TCS", "-s", "macd", "--csv"],
            vec!["stockwise", "backtest", "TCS", "--json"],
            vec!["stockwise", "screen", "growth", "--csv"],
            vec!["stockwise", "movers", "--csv"],
            vec!["stockwise", "sectors", "--json"],
            vec!["stockwise", "compare", "TCS", "INFY", "--csv"],
            vec!["stockwise", "correlate", "TCS", "INFY", "--csv"],
            vec!["stockwise", "sip", "TCS", "5000", "--json"],
            vec![
                "stockwise",
                "whatif",
                "TCS",
                "100000",
                "2024-01-15",
                "--json",
            ],
            vec!["stockwise", "returns", "TCS", "--csv"],
            vec!["stockwise", "dividends", "ITC", "--json"],
            vec!["stockwise", "tax", "in", "--csv"],
            vec!["stockwise", "sim", "history", "--json"],
            vec!["stockwise", "config", "show", "--json"],
            vec!["stockwise", "verdict", "TCS", "--json"],
            vec!["stockwise", "verdict", "TCS", "--explain"],
            vec!["stockwise", "insights", "TCS", "--json"],
            vec!["stockwise", "events", "TCS", "--json"],
            vec!["stockwise", "events", "TCS", "--csv"],
            vec!["stockwise", "analyze", "TCS", "--json"],
            vec!["stockwise", "deep", "TCS", "--json"],
            vec!["stockwise", "results", "TCS", "--quarters", "12", "--csv"],
            vec!["stockwise", "results", "TCS", "--annual", "--json"],
            vec![
                "stockwise",
                "results",
                "--universe",
                "nifty50",
                "--sort",
                "pat",
            ],
            vec!["stockwise", "results", "--holdings", "--json"],
            vec!["stockwise", "technical", "TCS", "--explain"],
            vec!["stockwise", "harvest", "--json"],
            vec!["stockwise", "harvest", "--csv"],
        ] {
            assert!(parses(&args), "{args:?} should parse");
        }
    }

    #[test]
    fn json_and_csv_are_mutually_exclusive() {
        for args in [
            vec!["stockwise", "quote", "TCS", "--json", "--csv"],
            vec!["stockwise", "portfolio", "--json", "--csv"],
            vec!["stockwise", "history", "TCS", "--csv", "--json"],
            vec!["stockwise", "backtest", "TCS", "--json", "--csv"],
        ] {
            assert!(!parses(&args), "{args:?} should be rejected");
        }
    }

    #[test]
    fn output_flags_only_where_they_make_sense() {
        // CSV only for tables; no output flags on actions that change data.
        assert!(!parses(&["stockwise", "technical", "TCS", "--csv"]));
        assert!(!parses(&["stockwise", "risk", "TCS", "--csv"]));
        assert!(!parses(&[
            "stockwise",
            "portfolio",
            "add",
            "TCS",
            "1",
            "1",
            "--json"
        ]));
        assert!(!parses(&[
            "stockwise",
            "portfolio",
            "--json",
            "add",
            "TCS",
            "1",
            "1"
        ]));
        assert!(!parses(&["stockwise", "watch", "add", "TCS", "--csv"]));
    }

    #[test]
    fn output_flags_map_to_formats() {
        let cli = Cli::try_parse_from(["stockwise", "portfolio", "show", "--csv"]).unwrap();
        let Commands::Portfolio {
            action: Some(PortfolioCmd::Show { out: show }),
            out,
            ..
        } = cli.command
        else {
            panic!("expected portfolio show");
        };
        assert_eq!(out.or(show), Format::Csv);
        assert_eq!(Format::from(JsonOutput { json: true }), Format::Json);
        assert_eq!(Format::from(TableOutput::default()), Format::Table);
    }

    #[test]
    fn lot_methods_and_pooled_tax_countries_parse() {
        use crate::lot_method::LotMethod;
        let sell = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).unwrap();
            let Commands::Portfolio {
                action:
                    Some(PortfolioCmd::Sell {
                        lots,
                        lot_method,
                        preview,
                        ..
                    }),
                ..
            } = cli.command
            else {
                panic!("expected portfolio sell");
            };
            (lots, lot_method, preview)
        };
        assert_eq!(
            sell(&[
                "stockwise",
                "portfolio",
                "sell",
                "AAPL",
                "10",
                "--lot-method",
                "hifo",
                "--preview"
            ]),
            (Vec::new(), Some(LotMethod::Hifo), true)
        );
        for name in ["mintax", "min-tax", "MinTax"] {
            assert_eq!(
                sell(&[
                    "stockwise",
                    "portfolio",
                    "sell",
                    "AAPL",
                    "10",
                    "--lot-method",
                    name
                ])
                .1,
                Some(LotMethod::MinTax)
            );
        }
        // Lots named by hand now preview too.
        assert_eq!(
            sell(&[
                "stockwise",
                "portfolio",
                "sell",
                "AAPL",
                "10",
                "--lots",
                "2,1",
                "--preview"
            ]),
            (vec![2, 1], None, true)
        );
        assert_eq!(
            sell(&["stockwise", "portfolio", "sell", "AAPL", "10"]),
            (Vec::new(), None, false)
        );
        // Naming lots and a method at once, or an unknown method, is refused.
        for bad in [
            &[
                "stockwise",
                "portfolio",
                "sell",
                "AAPL",
                "10",
                "--lots",
                "1",
                "--lot-method",
                "lifo",
            ][..],
            &[
                "stockwise",
                "portfolio",
                "sell",
                "AAPL",
                "10",
                "--lot-method",
                "average",
            ][..],
        ] {
            assert!(!parses(bad), "{bad:?} should be rejected");
        }

        let cli = Cli::try_parse_from(["stockwise", "harvest", "--lot-method", "fifo"]).unwrap();
        let Commands::Harvest { lot_method, .. } = cli.command else {
            panic!("expected harvest");
        };
        assert_eq!(lot_method, Some(LotMethod::Fifo));
        let cli = Cli::try_parse_from(["stockwise", "harvest"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Harvest {
                lot_method: None,
                ..
            }
        ));

        for (arg, name) in [("uk", "uk"), ("ca", "ca"), ("canada", "ca")] {
            let cli = Cli::try_parse_from(["stockwise", "tax", arg, "--json"]).unwrap();
            let Commands::Tax {
                action: None,
                country: Some(c),
                ..
            } = cli.command
            else {
                panic!("expected tax {arg}");
            };
            assert_eq!(value_name(c), name);
        }
        for (arg, fy) in [("uk", "2024-25"), ("ca", "2025")] {
            let cli =
                Cli::try_parse_from(["stockwise", "tax", "export", arg, "--fy", fy, "--json"])
                    .unwrap();
            let Commands::Tax {
                action:
                    Some(TaxCmd::Export {
                        country: Some(c),
                        fy: Some(year),
                        json: true,
                        ..
                    }),
                ..
            } = cli.command
            else {
                panic!("expected tax export {arg}");
            };
            assert_eq!((value_name(c).as_str(), year.as_str()), (arg, fy));
        }
    }

    #[test]
    fn portfolio_xray_subcommand_parses() {
        let cli = Cli::try_parse_from(["stockwise", "portfolio", "xray", "--json"]).unwrap();
        assert!(matches!(
            cli.command,
            Commands::Portfolio {
                action: Some(PortfolioCmd::Xray { json: true }),
                ..
            }
        ));

        let cli_alias = Cli::try_parse_from(["stockwise", "portfolio", "x-ray"]).unwrap();
        assert!(matches!(
            cli_alias.command,
            Commands::Portfolio {
                action: Some(PortfolioCmd::Xray { json: false }),
                ..
            }
        ));
    }

    #[test]
    fn config_subcommands_parse() {
        assert!(parses(&["stockwise", "config"]));
        assert!(parses(&["stockwise", "config", "path"]));
        assert!(parses(&["stockwise", "config", "init", "--force"]));
        assert!(!parses(&["stockwise", "config", "path", "--json"]));
    }

    fn with_config(text: &str) -> clap::Command {
        let cmd = build_cli();
        let names: Vec<String> = period_defaults(&cmd).into_iter().map(|(c, _)| c).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let cfg = config::parse(text, &refs).unwrap();
        with_config_defaults(cmd, &cfg)
    }

    fn matches(cmd: clap::Command, args: &[&str]) -> Cli {
        Cli::from_arg_matches(&cmd.try_get_matches_from(args).unwrap()).unwrap()
    }

    #[test]
    fn config_file_sets_defaults_and_flags_still_win() {
        let cfg = "market = \"us\"\nai = true\n[periods]\ntechnical = \"6mo\"\n";

        let cli = matches(with_config(cfg), &["stockwise", "technical", "AAPL"]);
        assert_eq!(cli.market, Market::Us, "config beats the built-in default");
        assert!(cli.ai && !cli.no_ai);
        let Commands::Technical { period, .. } = cli.command else {
            panic!("expected technical");
        };
        assert_eq!(period, "6mo");

        let cli = matches(
            with_config(cfg),
            &[
                "stockwise",
                "-m",
                "in",
                "--no-ai",
                "technical",
                "TCS",
                "-p",
                "1y",
            ],
        );
        assert_eq!(cli.market, Market::In, "a flag beats the config file");
        assert!(cli.no_ai);
        let Commands::Technical { period, .. } = cli.command else {
            panic!("expected technical");
        };
        assert_eq!(period, "1y");

        // Other commands keep their built-in default period.
        let cli = matches(with_config(cfg), &["stockwise", "risk", "TCS"]);
        let Commands::Risk { period, .. } = cli.command else {
            panic!("expected risk");
        };
        assert_eq!(period, "1y");
    }

    #[test]
    fn help_shows_the_config_default() {
        let mut cmd = with_config("[periods]\nbacktest = \"5y\"\n");
        let help = cmd
            .find_subcommand_mut("backtest")
            .unwrap()
            .render_long_help()
            .to_string();
        assert!(help.contains("[default: 5y]"), "{help}");
    }

    #[test]
    fn period_defaults_cover_every_period_command() {
        let names: Vec<String> = period_defaults(&build_cli())
            .into_iter()
            .map(|(c, _)| c)
            .collect();
        for cmd in ["technical", "history", "risk", "backtest", "sip", "deep"] {
            assert!(names.iter().any(|n| n == cmd), "{cmd} takes --period");
        }
        assert!(!names.iter().any(|n| n == "quote"));
    }

    fn options_cmd(args: &[&str]) -> (Option<OptionsCmd>, Option<String>, String) {
        let cli = Cli::try_parse_from(args).unwrap_or_else(|e| panic!("{args:?}: {e}"));
        match cli.command {
            Commands::Options {
                action,
                symbol,
                period,
            } => (action, symbol, period),
            _ => panic!("not the options command"),
        }
    }

    #[test]
    fn options_keeps_the_bare_expected_moves_form() {
        let (action, symbol, period) = options_cmd(&["stockwise", "options", "TCS", "-p", "3mo"]);
        assert!(action.is_none());
        assert_eq!(symbol.as_deref(), Some("TCS"));
        assert_eq!(period, "3mo");

        let (action, ..) = options_cmd(&["stockwise", "options", "moves", "TCS"]);
        assert!(matches!(action, Some(OptionsCmd::Moves { symbol, .. }) if symbol == "TCS"));

        let (action, ..) = options_cmd(&[
            "stockwise",
            "options",
            "chain",
            "NIFTY",
            "-e",
            "2026-10-27",
            "-n",
            "5",
        ]);
        match action {
            Some(OptionsCmd::Chain {
                symbol,
                expiry,
                strikes,
                ..
            }) => {
                assert_eq!(symbol, "NIFTY");
                assert_eq!(expiry, chrono::NaiveDate::from_ymd_opt(2026, 10, 27));
                assert_eq!(strikes, 5);
            }
            _ => panic!("expected options chain"),
        }
        let (action, ..) = options_cmd(&["stockwise", "options", "max-pain", "NIFTY"]);
        assert!(matches!(action, Some(OptionsCmd::Maxpain { .. })));
        let (action, ..) = options_cmd(&["stockwise", "options", "pcr", "AAPL", "--json"]);
        assert!(matches!(action, Some(OptionsCmd::Pcr { json: true, .. })));
        let (action, ..) = options_cmd(&["stockwise", "options", "oi", "NIFTY"]);
        match action {
            Some(OptionsCmd::Oi {
                symbol,
                expiry,
                top,
                json,
                explain,
            }) => {
                assert_eq!(symbol, "NIFTY");
                assert_eq!(expiry, None);
                assert_eq!(top, 5);
                assert!(!json);
                assert!(!explain);
            }
            _ => panic!("expected options oi"),
        }
        let (action, ..) = options_cmd(&[
            "stockwise",
            "fno",
            "oi",
            "BANKNIFTY",
            "-n",
            "3",
            "--json",
            "--explain",
        ]);
        match action {
            Some(OptionsCmd::Oi {
                symbol,
                expiry,
                top,
                json,
                explain,
            }) => {
                assert_eq!(symbol, "BANKNIFTY");
                assert_eq!(expiry, None);
                assert_eq!(top, 3);
                assert!(json);
                assert!(explain);
            }
            _ => panic!("expected fno oi"),
        }
        let (action, ..) = options_cmd(&["stockwise", "options", "open-interest", "RELIANCE"]);
        assert!(matches!(action, Some(OptionsCmd::Oi { symbol, .. }) if symbol == "RELIANCE"));

        let (action, ..) = options_cmd(&[
            "stockwise",
            "options",
            "payoff",
            "NIFTY",
            "--leg",
            "buy call 24500",
            "--leg",
            "sell call 24800 @ 40",
            "--lots",
            "2",
            "--today",
        ]);
        match action {
            Some(OptionsCmd::Payoff {
                symbol,
                legs,
                strategy,
                lots,
                today,
                ..
            }) => {
                assert_eq!(symbol, "NIFTY");
                assert_eq!(legs.len(), 2);
                assert_eq!(legs[1].price, Some(40.0));
                assert!(strategy.is_none());
                assert_eq!(lots, 2);
                assert!(today);
            }
            _ => panic!("expected options payoff"),
        }
        let (action, ..) = options_cmd(&[
            "stockwise",
            "options",
            "payoff",
            "SENSEX",
            "--strategy",
            "iron-condor",
            "-w",
            "500",
        ]);
        assert!(matches!(
            action,
            Some(OptionsCmd::Payoff {
                strategy: Some(StrategyArg::IronCondor),
                width: Some(w),
                ..
            }) if w == 500.0
        ));
        for bad in [
            vec![
                "stockwise",
                "options",
                "payoff",
                "NIFTY",
                "--leg",
                "hold call 100",
            ],
            vec![
                "stockwise",
                "options",
                "payoff",
                "NIFTY",
                "--strategy",
                "condor",
            ],
            vec!["stockwise", "options", "payoff", "NIFTY", "-e", "27/10"],
            vec![
                "stockwise",
                "options",
                "payoff",
                "NIFTY",
                "-s",
                "straddle",
                "--lot-size",
                "0",
            ],
        ] {
            assert!(Cli::try_parse_from(&bad).is_err(), "{bad:?}");
        }

        assert!(Cli::try_parse_from(["stockwise", "options"]).is_err());
        assert!(
            Cli::try_parse_from(["stockwise", "options", "chain", "NIFTY", "-e", "27/10"]).is_err()
        );
    }

    #[test]
    fn mf_commands_parse() {
        for args in [
            vec!["stockwise", "mf", "search", "parag", "parikh", "flexi"],
            vec!["stockwise", "mf", "nav", "122639", "120465", "--json"],
            vec!["stockwise", "mf", "history", "122639", "-p", "3y"],
            vec!["stockwise", "mf", "sip", "122639", "5000", "-p", "max"],
            vec!["stockwise", "mf", "screen"],
            vec![
                "stockwise",
                "mf",
                "screen",
                "flexi",
                "cap",
                "--sort",
                "5y",
                "--plan",
                "all",
            ],
            vec!["stockwise", "mf", "overlap", "SPY", "QQQ", "-m", "us"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        assert!(Cli::try_parse_from(["stockwise", "mf", "nav", "abc"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "mf", "history", "1", "-p", "3x"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "mf", "screen", "--sort", "2y"]).is_err());
        assert!(Cli::try_parse_from(["stockwise", "mf"]).is_err());

        let cli = Cli::try_parse_from([
            "stockwise",
            "mf",
            "screen",
            "elss",
            "--sort",
            "ter",
            "--max-ter",
            "0.9%",
        ])
        .unwrap();
        match cli.command {
            Commands::Mf {
                action: MfCmd::Screen { sort, max_ter, .. },
            } => {
                assert!(matches!(sort, MfSort::Ter));
                assert_eq!(max_ter, Some(0.9));
            }
            _ => panic!("expected mf screen"),
        }
        for bad in ["0", "-1", "9", "x"] {
            assert!(
                Cli::try_parse_from(["stockwise", "mf", "screen", "elss", "--max-ter", bad])
                    .is_err(),
                "--max-ter {bad}"
            );
        }
    }

    #[test]
    fn trade_broker_flag_and_order_types_parse() {
        for args in [
            vec!["stockwise", "trade", "--broker", "zerodha", "holdings"],
            vec!["stockwise", "trade", "holdings", "--broker", "kite"],
            vec!["stockwise", "trade", "orders", "--broker", "Upstox"],
            vec!["stockwise", "trade", "login", "--broker", "fyers"],
            vec![
                "stockwise",
                "trade",
                "config",
                "--keyring",
                "--broker",
                "dhan",
            ],
            vec![
                "stockwise",
                "trade",
                "sell",
                "TCS",
                "5",
                "--trigger",
                "3400",
            ],
            vec![
                "stockwise",
                "trade",
                "sell",
                "TCS",
                "5",
                "--trigger",
                "3400",
                "--limit",
                "3390",
            ],
            vec![
                "stockwise",
                "trade",
                "buy",
                "TCS",
                "5",
                "--limit",
                "3300",
                "--dry-run",
            ],
            vec![
                "stockwise",
                "trade",
                "gtt",
                "sell",
                "TCS",
                "5",
                "--trigger",
                "3400",
                "--limit",
                "3390",
            ],
            vec!["stockwise", "trade", "gtt", "list"],
            vec!["stockwise", "trade", "gtt", "cancel", "12345", "--yes"],
            vec!["stockwise", "import", "groww", "h.csv"],
            vec!["stockwise", "import", "upstox", "h.csv"],
            vec!["stockwise", "import", "cas", "cas.json"],
            vec!["stockwise", "import", "cams", "cas.json"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        // GTT needs both prices; unknown brokers are rejected.
        assert!(
            Cli::try_parse_from([
                "stockwise",
                "trade",
                "gtt",
                "sell",
                "TCS",
                "5",
                "--trigger",
                "1"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from(["stockwise", "trade", "--broker", "robinhood", "holdings"])
                .is_err()
        );
    }

    #[test]
    fn trade_selftest_sync_and_gtt_list_flags_parse() {
        for args in [
            vec!["stockwise", "trade", "selftest"],
            vec![
                "stockwise",
                "trade",
                "selftest",
                "--broker",
                "dhan",
                "--json",
            ],
            vec!["stockwise", "trade", "selftest", "--redact-amounts"],
            vec!["stockwise", "trade", "sync", "--broker", "zerodha"],
            vec![
                "stockwise",
                "trade",
                "sync",
                "--since",
                "2026-10-01",
                "--apply",
            ],
            vec![
                "stockwise",
                "trade",
                "sync",
                "--apply",
                "--notify",
                "--json",
            ],
            vec!["stockwise", "trade", "gtt", "list", "--notify", "--json"],
            vec!["stockwise", "trade", "gtt", "show"],
        ] {
            assert!(Cli::try_parse_from(&args).is_ok(), "{args:?} should parse");
        }
        // Selftest never takes order flags.
        assert!(Cli::try_parse_from(["stockwise", "trade", "selftest", "--yes"]).is_err());
        let cli =
            Cli::try_parse_from(["stockwise", "trade", "sync", "--since", "2026-10-01"]).unwrap();
        let Commands::Trade {
            action:
                TradeCmd::Sync {
                    since,
                    apply,
                    notify,
                    ..
                },
            ..
        } = cli.command
        else {
            panic!("expected trade sync");
        };
        assert_eq!(since.as_deref(), Some("2026-10-01"));
        assert!(!apply && !notify, "sync previews by default");
    }

    #[test]
    fn trade_defaults_to_angel() {
        // SAFETY of the default: an unset STOCKWISE_BROKER keeps 0.3 behaviour.
        if std::env::var_os("STOCKWISE_BROKER").is_some() {
            return;
        }
        let cli = Cli::try_parse_from(["stockwise", "trade", "holdings"]).unwrap();
        let Commands::Trade { broker, .. } = cli.command else {
            panic!("expected trade");
        };
        assert_eq!(broker, brokers::BrokerKind::Angel);
    }

    #[test]
    fn fundamental_score_cli_parses() {
        let cli =
            Cli::try_parse_from(["stockwise", "fundamental", "score", "TCS", "--json"]).unwrap();
        match cli.command {
            Commands::Fundamental {
                action,
                symbol,
                json,
                explain,
            } => {
                assert!(
                    matches!(action, Some(FundamentalCmd::Score { symbol, json: true, explain: false }) if symbol == "TCS")
                );
                assert_eq!(symbol, None);
                assert!(!json);
                assert!(!explain);
            }
            _ => panic!("expected fundamental score"),
        }

        let cli = Cli::try_parse_from(["stockwise", "score", "RELIANCE", "--explain"]).unwrap();
        match cli.command {
            Commands::Fundamental {
                action,
                symbol,
                json,
                explain,
            } => {
                assert!(action.is_none());
                assert_eq!(symbol.as_deref(), Some("RELIANCE"));
                assert!(!json);
                assert!(explain);
            }
            _ => panic!("expected score command"),
        }

        let cli = Cli::try_parse_from(["stockwise", "scorecard", "INFY", "--json"]).unwrap();
        match cli.command {
            Commands::Fundamental {
                action,
                symbol,
                json,
                explain,
            } => {
                assert!(action.is_none());
                assert_eq!(symbol.as_deref(), Some("INFY"));
                assert!(json);
                assert!(!explain);
            }
            _ => panic!("expected scorecard command"),
        }
    }

    #[test]
    fn value_names_match_handler_strings() {
        assert_eq!(value_name(CostsArg::InDelivery), "in-delivery");
        assert_eq!(value_name(FillArg::NextOpen), "next-open");
        assert_eq!(value_name(ImportSource::Kite), "kite");
        assert_eq!(value_name(ImportSource::Groww), "groww");
        assert_eq!(value_name(ImportSource::Cas), "cas");
        assert_eq!(value_name(TaxCountry::In), "in");
        assert_eq!(value_name(AlertWhen::Above), "above");
        assert_eq!(value_name(DaemonMode::Longterm), "longterm");
    }

    #[test]
    fn daemon_once_flag_parses() {
        let once = |args: &[&str]| match Cli::try_parse_from(args).unwrap().command {
            Commands::Daemon { once, .. } => once,
            _ => panic!("not a daemon command"),
        };
        assert!(!once(&["stockwise", "daemon", "intraday", "25000"]));
        assert!(once(&["stockwise", "daemon", "intraday", "--once"]));
        assert!(once(&[
            "stockwise",
            "daemon",
            "intraday",
            "25000",
            "--once"
        ]));
    }

    #[test]
    fn help_and_quickstart_make_no_buy_sell_claims() {
        use clap::CommandFactory;
        let mut cmd = Cli::command();
        let verdict = cmd.find_subcommand_mut("verdict").unwrap();
        let about = verdict.get_about().unwrap().to_string();
        assert!(about.contains("6-pillar score"), "{about}");
        crate::action::testing::assert_action_well_formed(&about);
        assert_eq!(
            verdict.get_all_aliases().count(),
            0,
            "verdict has no aliases"
        );
        crate::action::testing::assert_action_well_formed(&curated_quickstart_help(false));
    }

    #[test]
    fn quickstart_points_new_users_to_init() {
        let new = curated_quickstart_help(true);
        assert!(new.contains("New here?") && new.contains("stockwise init"));
        assert!(!curated_quickstart_help(false).contains("New here?"));
        crate::action::testing::assert_action_well_formed(&new);
    }

    #[test]
    fn bare_symbol_and_quickstart_help_work() {
        let help = curated_quickstart_help(false);
        assert!(help.contains("StockWise"));
        assert!(help.contains("verdict <SYM>"));
        assert!(help.contains("--help-all"));

        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_bare_symbol_invocation(&s(&["stockwise", "RELIANCE"]), Market::In),
            Some(("RELIANCE".into(), Market::In, Format::Table))
        );
        assert_eq!(
            parse_bare_symbol_invocation(
                &s(&["stockwise", "AAPL", "-m", "us", "--json"]),
                Market::In
            ),
            Some(("AAPL".into(), Market::Us, Format::Json))
        );
        assert_eq!(
            parse_bare_symbol_invocation(&s(&["stockwise", "nifty"]), Market::In),
            Some(("nifty".into(), Market::In, Format::Table))
        );
        // Subcommands and lowercase typos must not be treated as bare tickers.
        assert_eq!(
            parse_bare_symbol_invocation(&s(&["stockwise", "quote"]), Market::In),
            None
        );
        assert_eq!(
            parse_bare_symbol_invocation(&s(&["stockwise", "growht"]), Market::In),
            None
        );
        // Single-letter US tickers: the uppercase letter is a ticker even
        // though the lowercase one is a command alias (#147).
        for t in ["C", "T", "D", "A", "W", "P", "Q"] {
            assert_eq!(
                parse_bare_symbol_invocation(&s(&["stockwise", t, "-m", "us"]), Market::In),
                Some((t.into(), Market::Us, Format::Table)),
                "{t}"
            );
        }
        assert_eq!(
            parse_bare_symbol_invocation(&s(&["stockwise", "C", "--json", "-m", "us"]), Market::In),
            Some(("C".into(), Market::Us, Format::Json))
        );
        // The default market counts too (config or STOCKWISE_MARKET).
        assert_eq!(
            parse_bare_symbol_invocation(&s(&["stockwise", "T"]), Market::Us),
            Some(("T".into(), Market::Us, Format::Table))
        );
        // A longer word that is a command in capitals is a ticker only with
        // an explicit -m (Allstate is `ALL`, UiPath `PATH`); otherwise clap
        // reports the mistake and suggests the command.
        assert_eq!(
            parse_bare_symbol_invocation(&s(&["stockwise", "PATH", "-m", "us"]), Market::In),
            Some(("PATH".into(), Market::Us, Format::Table))
        );
        assert_eq!(
            parse_bare_symbol_invocation(&s(&["stockwise", "QUOTE"]), Market::In),
            None
        );
        // A command typed exactly, or in mixed case, is never a ticker.
        for word in ["quote", "c", "Quote", "Compare"] {
            assert_eq!(
                parse_bare_symbol_invocation(&s(&["stockwise", word, "-m", "us"]), Market::In),
                None,
                "{word}"
            );
        }
    }

    #[test]
    fn lowercase_single_letter_aliases_still_run_commands() {
        // `c` is `compare`, `q` is `quote`: clap takes them before any
        // bare-symbol fallback, and `C` is not a command, so it errors in
        // clap and reaches the fallback.
        let cli = Cli::try_parse_from(["stockwise", "c", "TCS", "INFY"]).unwrap();
        assert!(matches!(cli.command, Commands::Compare { .. }));
        let cli = Cli::try_parse_from(["stockwise", "q", "C", "-m", "us"]).unwrap();
        assert!(matches!(cli.command, Commands::Quote { .. }));
        // The escape for a ticker that shares a name: `quote C`.
        let cli = Cli::try_parse_from(["stockwise", "quote", "C", "-m", "us"]).unwrap();
        assert!(matches!(cli.command, Commands::Quote { .. }));
        let Err(err) = Cli::try_parse_from(["stockwise", "C", "-m", "us"]) else {
            panic!("`C` must not parse as a command");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    #[test]
    fn equity_comp_commands_parse() {
        use commands::{EquityCompCmd, EquityFormat, EquityReportArgs};
        let parse = |args: &[&str]| -> (Option<EquityCompCmd>, EquityReportArgs) {
            let mut argv = vec!["stockwise", "equity-comp"];
            argv.extend_from_slice(args);
            match Cli::try_parse_from(&argv) {
                Ok(Cli {
                    command: Commands::EquityComp { action, report },
                    ..
                }) => (action, report),
                Ok(_) => panic!("{argv:?} is not equity-comp"),
                Err(e) => panic!("{argv:?} does not parse:\n{e}"),
            }
        };
        let (action, report) = parse(&[]);
        assert!(action.is_none() && !report.json && !report.offline);
        let (_, report) = parse(&[
            "--residence",
            "IN",
            "--base",
            "inr",
            "--warn-pct",
            "12.5",
            "--high-pct",
            "25",
            "--offline",
            "--json",
        ]);
        assert_eq!(report.base.as_deref(), Some("INR"));
        assert_eq!((report.warn_pct, report.high_pct), (Some(12.5), Some(25.0)));
        assert!(report.residence.is_some() && report.json && report.offline);

        let (action, _) = parse(&[
            "import",
            "G&L_Expanded.xlsx",
            "--format",
            "etrade",
            "--account",
            "work",
            "--espp-discount",
            "15",
            "--replace",
        ]);
        let Some(EquityCompCmd::Import(args)) = action else {
            panic!("{action:?}")
        };
        assert_eq!(args.format, EquityFormat::Etrade);
        assert_eq!(args.account.as_deref(), Some("work"));
        assert_eq!(
            args.espp_discount.map(|d| d.to_string()).as_deref(),
            Some("15")
        );
        assert!(args.replace && !args.no_lots);
        let (action, _) = parse(&[
            "import",
            "r.csv",
            "--format",
            "shareworks",
            "--symbol",
            "ACME",
            "--no-lots",
        ]);
        assert!(
            matches!(action, Some(EquityCompCmd::Import(a)) if a.no_lots && a.symbol.as_deref() == Some("ACME"))
        );
        // --format is required, and an out-of-range discount is refused.
        assert!(Cli::try_parse_from(["stockwise", "equity-comp", "import", "x.csv"]).is_err());
        assert!(
            Cli::try_parse_from([
                "stockwise",
                "equity-comp",
                "import",
                "x.csv",
                "--format",
                "generic",
                "--espp-discount",
                "150"
            ])
            .is_err()
        );

        let (action, _) = parse(&[
            "grant",
            "add",
            "GOOGL",
            "400",
            "--start",
            "2025-02-15",
            "--cliff",
            "12",
        ]);
        let Some(EquityCompCmd::Grant(commands::EquityGrantCmd::Add {
            months,
            every,
            cliff,
            ..
        })) = action
        else {
            panic!("{action:?}")
        };
        assert_eq!((months, every, cliff), (48, 3, 12));
        assert!(matches!(
            parse(&["grant", "rm", "G1"]).0,
            Some(EquityCompCmd::Grant(
                commands::EquityGrantCmd::Remove { .. }
            ))
        ));
        assert!(matches!(
            parse(&["employer", "GOOGL", "--warn-pct", "10"]).0,
            Some(EquityCompCmd::Employer { .. })
        ));
        // Also as an import source, with --format.
        let cli = Cli::try_parse_from([
            "stockwise",
            "import",
            "equity-comp",
            "vests.csv",
            "--format",
            "generic",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Commands::Import {
                source: ImportSource::EquityComp,
                format: Some(EquityFormat::Generic),
                ..
            }
        ));
    }

    #[test]
    fn networth_commands_parse() {
        use commands::{NetworthCmd, NetworthReportArgs};
        use networth::{Compounding, Rate, Setting};
        let parse = |args: &[&str]| -> (Option<NetworthCmd>, NetworthReportArgs) {
            let mut argv = vec!["stockwise", "networth"];
            argv.extend_from_slice(args);
            match Cli::try_parse_from(&argv) {
                Ok(Cli {
                    command: Commands::Networth { action, report },
                    ..
                }) => (action, report),
                Ok(_) => panic!("{argv:?} is not networth"),
                Err(e) => panic!("{argv:?} does not parse:\n{e}"),
            }
        };
        let date = |s: &str| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap();

        // The report, with its options.
        let (action, report) = parse(&[]);
        assert!(action.is_none());
        assert!(report.base.is_none() && report.as_of.is_none() && !report.json && !report.offline);
        let (_, report) = parse(&[
            "--base",
            "usd",
            "--as-of",
            "2027-03-31",
            "--offline",
            "--json",
        ]);
        assert_eq!(report.base.as_deref(), Some("USD"));
        assert_eq!(report.as_of, Some(date("2027-03-31")));
        assert!(report.json && report.offline);

        // add: kind by alias, Indian units, exact rate, kind-specific terms.
        let (action, _) = parse(&[
            "add",
            "fd",
            "HDFC FD",
            "2L",
            "--rate",
            "7.25",
            "--maturity",
            "2027-03-31",
            "--compounding",
            "Quarterly",
            "--start",
            "2025-01-01",
            "--notes",
            "joint",
        ]);
        let Some(NetworthCmd::Add {
            kind,
            name,
            amount,
            terms,
        }) = action
        else {
            panic!("expected networth add");
        };
        assert_eq!(kind.key(), "fd");
        assert_eq!((name.as_str(), amount), ("HDFC FD", 20_000_000));
        assert_eq!(terms.rate, Some(Rate(72_500)));
        assert_eq!(terms.compounding, Some(Compounding::Quarterly));
        assert_eq!(terms.start, Some(date("2025-01-01")));
        assert_eq!(terms.maturity, Some(date("2027-03-31")));
        assert_eq!(terms.notes.as_deref(), Some("joint"));
        let (action, _) = parse(&["add", "Roth_IRA", "Roth", "42,000.50", "--currency", "usd"]);
        let Some(NetworthCmd::Add {
            kind,
            amount,
            terms,
            ..
        }) = action
        else {
            panic!("expected networth add");
        };
        assert_eq!((kind.key(), amount), ("roth-ira", 4_200_050));
        assert_eq!(terms.currency.as_deref(), Some("USD"));
        let (action, _) = parse(&["add", "ppf", "PPF SBI", "450000", "--compounding", "fy"]);
        assert!(matches!(
            action,
            Some(NetworthCmd::Add { terms, .. }) if terms.compounding == Some(Compounding::Fy)
        ));

        // edit: set and clear.
        let (action, _) = parse(&[
            "edit",
            "3",
            "--amount",
            "2.1L",
            "--rate",
            "none",
            "--maturity",
            "none",
            "--name",
            "SBI FD",
        ]);
        let Some(NetworthCmd::Edit {
            id,
            amount,
            rate,
            maturity,
            name,
            ..
        }) = action
        else {
            panic!("expected networth edit");
        };
        assert_eq!((id, amount), (3, Some(21_000_000)));
        assert_eq!(rate, Some(Setting(None)));
        assert_eq!(maturity, Some(Setting(None)));
        assert_eq!(name.as_deref(), Some("SBI FD"));
        let (action, _) = parse(&["edit", "3", "--rate", "7.1", "--maturity", "2036-04-01"]);
        let Some(NetworthCmd::Edit { rate, maturity, .. }) = action else {
            panic!("expected networth edit");
        };
        assert_eq!(rate, Some(Setting(Some(Rate(71_000)))));
        assert_eq!(maturity, Some(Setting(Some(date("2036-04-01")))));

        // remove (and its alias), list, kinds.
        for verb in ["remove", "rm"] {
            let (action, _) = parse(&[verb, "4"]);
            assert!(matches!(action, Some(NetworthCmd::Remove { id: 4 })));
        }
        let (action, _) = parse(&["list", "--csv"]);
        assert!(matches!(action, Some(NetworthCmd::List { out }) if out.csv && !out.json));
        let (action, _) = parse(&["kinds", "--json"]);
        assert!(matches!(action, Some(NetworthCmd::Kinds { json: true })));

        // Refused: unknown kind, bad amount or rate, a future start, report
        // options on an action, a missing amount.
        for args in [
            vec!["add", "spaceship", "X", "100"],
            vec!["add", "fd", "X", "0"],
            vec!["add", "fd", "X", "-5"],
            vec!["add", "fd", "X", "lots"],
            vec!["add", "fd", "X", "100", "--rate", "75"],
            vec!["add", "fd", "X", "100", "--start", "2999-01-01"],
            vec!["add", "fd", "X", "100", "--compounding", "daily"],
            vec!["add", "fd", "X", "100", "--currency", "rupees"],
            vec!["add", "fd", "X"],
            vec!["edit", "x", "--amount", "5"],
            vec!["list", "--json", "--csv"],
            vec!["--as-of", "31-03-2027"],
            vec!["--json", "list"],
        ] {
            let mut argv = vec!["stockwise", "networth"];
            argv.extend(args.iter().copied());
            assert!(
                Cli::try_parse_from(&argv).is_err(),
                "{argv:?} should be rejected"
            );
        }
    }
}

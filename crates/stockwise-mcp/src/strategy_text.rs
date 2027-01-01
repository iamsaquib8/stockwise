//! Strategies as `run_backtest` and `check_strategy` get them: a built-in name, the path of a file, or the
//! text of one. A text is only read as settings. It is never saved, and nothing in it is opened as a file.

use crate::ToolError;
use crate::server::{DISCLAIMER, required_str};
use serde_json::{Map, Value, json};
use stockwise_engine::calendar::BarSize;
use stockwise_engine::{
    EngineError, StrategyKind, TomlStrategySpec, Weights, resolve_strategy_spec,
};
use stockwise_types::{InstrumentId, Qty};

/// The longest text of one argument. The example files have a few hundred characters.
const MAX_TEXT: usize = 16 * 1024;

/// One strategy to test.
#[derive(Debug, Clone)]
pub(crate) enum Source {
    /// A built-in strategy, or the real path of a file.
    Named(String),
    Text {
        text: String,
        spec: Box<TomlStrategySpec>,
    },
}

impl Source {
    /// What to call it in a message.
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Named(name) => name,
            Self::Text { spec, .. } => spec.name.trim(),
        }
    }

    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Named(_) => None,
            Self::Text { text, .. } => Some(text),
        }
    }

    pub(crate) fn spec(&self, qty: Qty) -> Result<TomlStrategySpec, EngineError> {
        match self {
            Self::Named(name) => resolve_strategy_spec(name, qty),
            Self::Text { spec, .. } => Ok((**spec).clone()),
        }
    }
}

/// A file has a setting on each line. Neither a name nor a path has two lines.
fn is_text(raw: &str) -> bool {
    raw.contains('\n') && raw.contains('=')
}

/// The strategy that `raw` names or describes. `size` is the one that a test sets for all.
pub(crate) fn one(raw: &str, size: Option<&str>) -> Result<Source, ToolError> {
    if is_text(raw) {
        return read(raw, size);
    }
    crate::strategy_file::checked(raw).map(Source::Named).map_err(|why| {
        if raw.contains('=') && !raw.ends_with(".toml") {
            return ToolError::invalid(
                "this is neither a strategy name nor a path; to give the text of a strategy file, put each \
                 setting on its own line",
            );
        }
        why
    })
}

/// The strategies of `compare_with`: names and paths with commas between them, and texts. A line with
/// `---` stands before and after a text.
pub(crate) fn several(raw: &str, size: Option<&str>) -> Result<Vec<Source>, ToolError> {
    ensure_size(raw)?;
    let mut texts = 0;
    let mut parts = vec![String::new()];
    for line in raw.lines() {
        if line.trim() == "---" {
            parts.push(String::new());
        } else if let Some(part) = parts.last_mut() {
            part.push_str(line);
            part.push('\n');
        }
    }
    let mut all = Vec::new();
    for part in parts.iter().map(|part| part.trim()) {
        if is_text(part) {
            texts += 1;
            // The lines are counted from the start of each text.
            let which = |why: &str| format!("text {texts} of `compare_with`: {why}");
            all.push(read(part, size).map_err(|why| why.reworded(which))?);
            continue;
        }
        for name in part.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            all.push(one(name, size)?);
        }
    }
    Ok(all)
}

fn ensure_size(text: &str) -> Result<(), ToolError> {
    if text.len() > MAX_TEXT {
        return Err(ToolError::invalid(format!(
            "the text of a strategy can have at most {MAX_TEXT} bytes, and this has {}",
            text.len()
        )));
    }
    Ok(())
}

/// The argument `strategy`. Empty lines before a text stay, so that a line in an error is the one that the
/// app sent.
pub(crate) fn given(args: &Map<String, Value>) -> Result<&str, ToolError> {
    let trimmed = required_str(args, "strategy")?;
    let raw = args.get("strategy").and_then(Value::as_str);
    Ok(raw.filter(|raw| is_text(raw)).unwrap_or(trimmed))
}

fn read(text: &str, size: Option<&str>) -> Result<Source, ToolError> {
    ensure_size(text)?;
    let spec = TomlStrategySpec::from_toml(text).map_err(|why| {
        ToolError::invalid(match why {
            // Names the line and shows it. The app wrote it, so nothing is given away.
            EngineError::TomlInlineParse(why) => format!("the strategy text cannot be read: {why}"),
            EngineError::NewerStrategyFile { found, supported, .. } => format!(
                "the strategy text has format_version {found}, but this version of StockWise reads up to {supported}"
            ),
            other => other.to_string(),
        })
    })?;
    check(&spec, size).map_err(|why| {
        let why = match why {
            EngineError::InvalidStrategySpec(why) => why,
            other => other.to_string(),
        };
        let line = line_of(text, &why)
            .map(|n| format!(", line {n}"))
            .unwrap_or_default();
        ToolError::invalid(format!("the strategy text is not valid{line}: {why}"))
    })?;
    Ok(Source::Text {
        text: text.to_string(),
        spec: Box::new(spec),
    })
}

/// All that is known of a strategy without symbols and prices, with the `size` of a test in place of its own.
pub(crate) fn check(spec: &TomlStrategySpec, size: Option<&str>) -> Result<(), EngineError> {
    // A rule on dividends is valid too, although the tools here cannot test it.
    let mut spec = (spec.clone())
        .with_references(Vec::new())
        .with_figures(stockwise_engine::Figures::default())
        .for_backtest();
    // The size of the bars comes with the test. On the smallest ones a rule can look at all others.
    spec.bars = BarSize::parse("1m");
    // A size that does not fit is refused with the test, as for a file.
    if let Some(sized) = size.and_then(|size| spec.clone().with_size(size).ok()) {
        spec = sized;
    }
    if spec.kind == StrategyKind::Rebalance && !matches!(spec.weights, Some(Weights::Table(_))) {
        // An equal-weight basket needs some, and which ones is said with the test.
        let some = (0..spec.top.unwrap_or(1).clamp(1, 1000)).map(|n| format!("S{n}").parse());
        let some: Result<Vec<InstrumentId>, _> = some.collect();
        spec = spec.with_symbols(&some?);
    }
    spec.build().map(|_| ())
}

/// The line of `text` that `why` is about: that of the condition it quotes, else that of the first
/// setting it names.
fn line_of(text: &str, why: &str) -> Option<usize> {
    let lines = || (1..).zip(text.lines().map(without_comment));
    let key = |line: &str| Some(line.split_once('=')?.0.trim().to_string());
    let line_of_key = |name: &str| {
        let mut lines = lines();
        Some(
            lines
                .find(|(_, line)| key(line).is_some_and(|key| key == name))?
                .0,
        )
    };
    // `exit item 1 "rsi(3 > 60", character 6: ...`
    let quoted = why.split_once(" item ").and_then(|(before, rest)| {
        let list = before.split_whitespace().last()?;
        let (_, rest) = rest.split_once('"')?;
        Some((list, rest.split_once("\", character ")?.0))
    });
    if let Some((list, condition)) = quoted
        && let Some(first) = line_of_key(list)
    {
        // Another condition can have the same words and more.
        let whole = ['"', '\''].map(|quote| format!("{quote}{condition}{quote}"));
        let with = |part: &str| {
            let mut lines = lines().filter(|(n, _)| *n >= first);
            Some(lines.find(|(_, line)| line.contains(part))?.0)
        };
        let found = whole.iter().find_map(|whole| with(whole));
        return found.or_else(|| with(condition)).or(Some(first));
    }
    let mut words = why.split(|c: char| !c.is_alphanumeric() && c != '_');
    words.find_map(line_of_key)
}

/// `line` of a TOML text up to its comment.
fn without_comment(line: &str) -> &str {
    let (mut quote, mut escaped) = (None, false);
    for (at, c) in line.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None if c == '#' => return &line[..at],
            None if c == '"' || c == '\'' => quote = Some(c),
            None => {}
        }
    }
    line
}

/// `check_strategy`: whether a text is a valid strategy, and what it does in plain words.
pub(crate) fn check_strategy(args: &Map<String, Value>) -> Result<Value, ToolError> {
    let raw = given(args)?;
    if !is_text(raw) {
        return Err(ToolError::invalid(
            "give the text of a strategy file, with each setting on its own line, not a name or a path; \
             list_strategies has examples",
        ));
    }
    let Source::Text { text, spec } = read(raw, None)? else {
        return Err(ToolError::invalid("give the text of a strategy file"));
    };
    let failed = |why: EngineError| ToolError::invalid(why.to_string());
    let looks_at = spec.reference_symbols().map_err(failed)?;
    let short = if spec.is_short() {
        " It sells short, which works in backtests only: not on paper with `stockwise run`, not for signals or alerts, \
         and not for Indian shares."
    } else {
        ""
    };
    // No tool of this server loads dividends or company figures.
    let next = if !spec.figure_names().map_err(failed)?.is_empty() {
        "tell the user to test it with `stockwise backtest` in a terminal: it looks at dividends or company figures, which \
         run_backtest does not know."
    } else {
        "give the same text to run_backtest."
    };
    // A rule for smaller bars than days needs a number that depends on them.
    let daily = spec.check_symbols().is_ok();
    Ok(json!({
        "valid": true,
        "name": spec.name.trim(),
        "understood": spec.explain(),
        "looks_at": looks_at.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "bars_before_first_signal": daily.then(|| spec.warmup_bars()),
        "strategy_text": text,
        "note": format!(
            "Only the text was checked. Nothing was downloaded, tested or saved. Every decision is made \
             when a bar has finished, and the order fills at the next bar's open.{short} Ask the user whether \
             `understood` is what they meant, then {next}"
        ),
        "disclaimer": DISCLAIMER,
    }))
}

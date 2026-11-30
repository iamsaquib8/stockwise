//! Family continuity: the accounts a spouse, family member or executor would
//! need to find, whether each has a nominee or beneficiary registered, and a
//! printable dossier (`stockwise continuity export`) that also says how to
//! restore the encrypted StockWise backup.
//!
//! The metadata lives in `continuity.json` in the data directory. It never
//! holds a secret: an account number is cut to its last 4 digits before it
//! is saved, and free text that looks like a password, PIN, key, token or
//! environment value is refused on input and removed again on display (for a
//! file edited by hand). The dossier is built from this file and the local
//! portfolio files only; it never reads broker files, notification secrets
//! in `config.toml` or the environment.
//!
//! Everything below works on plain inputs (no network), so each rule is
//! testable; `commands::continuity` reads the files and prints.

use crate::money;
use crate::portfolio::Portfolio;
use crate::tax::Country;
use anyhow::{Context, Result, bail};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

/// The metadata file in the data directory.
pub const FILE: &str = "continuity.json";
/// File format version.
pub const FORMAT_VERSION: u32 = 1;
/// The US estate-tax exemption for a non-resident alien's US-situated
/// assets: USD 60,000 (IRC 2101-2108), in cents. Exposure is flagged above
/// it, not at it.
pub const US_SITUS_THRESHOLD_CENTS: i64 = 6_000_000;
/// What a masked account id starts with: `••••1234`.
pub const MASK: &str = "••••";
/// Longest contact or claim note, in characters.
pub const MAX_NOTE: usize = 600;
/// Longest institution, contact or location, in characters.
pub const MAX_FIELD: usize = 200;
/// Longest jurisdiction or wrapper type, in characters.
const MAX_SHORT: usize = 40;
/// Written at the top of every dossier, so `export` can tell a file it may
/// replace from one it must not.
pub const MARKER: &str = "stockwise:continuity-dossier";

pub const DISCLAIMER: &str = "Educational information, not legal, tax or estate advice. \
Nominee, beneficiary and estate-tax rules differ by country and change: confirm them with \
each institution and a qualified adviser. StockWise is not a SEBI-registered investment \
adviser or research analyst.";

// ── The file ──

/// `continuity.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Continuity {
    #[serde(default)]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Household::is_empty")]
    pub household: Household,
    #[serde(default)]
    pub accounts: Vec<Account>,
}

/// People and places the family needs, whatever the account.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Household {
    /// Executor or trusted person: name and how to reach them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<String>,
    /// Tax adviser or chartered accountant: name and how to reach them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_adviser: Option<String>,
    /// Where the encrypted `.swbak` backups are kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup_location: Option<String>,
    /// Where the backup passphrase is kept (never the passphrase itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passphrase_location: Option<String>,
}

impl Household {
    pub fn is_empty(&self) -> bool {
        self.executor.is_none()
            && self.tax_adviser.is_none()
            && self.backup_location.is_none()
            && self.passphrase_location.is_none()
    }
}

/// One demat, brokerage, retirement or bank account.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    /// Short name used on the command line: `zerodha`, `vanguard-ira`.
    pub name: String,
    pub institution: String,
    /// The last 4 digits behind [`MASK`]; never the full number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_masked_id: Option<String>,
    /// Where the account is held: `IN`, `US`, `UK`, ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jurisdiction: Option<String>,
    /// demat, brokerage, ira, 401k, isa, sipp, nps, ppf, epf, bank, ...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrapper_type: Option<String>,
    #[serde(default)]
    pub nominee_or_beneficiary_registered: bool,
    /// How to reach the institution or start a claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contact_or_claim_notes: Option<String>,
    /// The StockWise portfolio the account holds: `default` or a named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portfolio: Option<String>,
    /// Only the lots of that portfolio saved under this broker account key
    /// (`zerodha`, `groww`: see `portfolio lots`); the whole portfolio when
    /// unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lot_account: Option<String>,
    /// Day of the last add or edit, `YYYY-MM-DD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
}

/// A change to one account from `continuity add|edit`. `None` leaves a
/// field as it is; an empty text clears it.
#[derive(Debug, Clone, Default)]
pub struct AccountChange {
    pub institution: Option<String>,
    pub account_id: Option<String>,
    pub jurisdiction: Option<String>,
    pub wrapper_type: Option<String>,
    pub nominee: Option<bool>,
    pub notes: Option<String>,
    /// `Some(None)` unlinks the portfolio and its lot account.
    pub portfolio: Option<Option<String>>,
    pub lot_account: Option<String>,
}

/// A change to the household fields. `None` leaves a field as it is; an
/// empty text clears it.
#[derive(Debug, Clone, Default)]
pub struct HouseholdChange {
    pub executor: Option<String>,
    pub tax_adviser: Option<String>,
    pub backup_location: Option<String>,
    pub passphrase_location: Option<String>,
}

impl HouseholdChange {
    pub fn is_empty(&self) -> bool {
        self.executor.is_none()
            && self.tax_adviser.is_none()
            && self.backup_location.is_none()
            && self.passphrase_location.is_none()
    }
}

impl Continuity {
    /// `continuity.json` in `data_dir`, or an empty one. Never writes.
    pub fn load_at(data_dir: &Path) -> Result<Self> {
        let c: Self = crate::store::load_from(&data_dir.join(FILE))?;
        c.check_version()?;
        Ok(c)
    }

    fn check_version(&self) -> Result<()> {
        if self.version > FORMAT_VERSION {
            bail!(
                "{} was written by a newer StockWise (format {}). Upgrade StockWise to change it.",
                FILE,
                self.version
            );
        }
        Ok(())
    }

    pub fn account(&self, name: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.name == name)
    }

    /// Add an account. Returns notes for the user (how the id was stored).
    pub fn add(&mut self, name: &str, change: AccountChange, today: &str) -> Result<Vec<String>> {
        self.check_version()?;
        let name = account_name(name)?;
        if self.account(&name).is_some() {
            bail!(
                "An account named `{name}` is already recorded; change it with \
                 `stockwise continuity edit {name}`"
            );
        }
        if change.institution.is_none() {
            bail!("--institution is required for a new account");
        }
        let mut a = Account {
            name,
            institution: String::new(),
            account_masked_id: None,
            jurisdiction: None,
            wrapper_type: None,
            nominee_or_beneficiary_registered: false,
            contact_or_claim_notes: None,
            portfolio: None,
            lot_account: None,
            updated: None,
        };
        let notes = a.apply(change)?;
        a.updated = Some(today.to_string());
        self.accounts.push(a);
        self.version = FORMAT_VERSION;
        Ok(notes)
    }

    /// Change an account. Nothing changes if any field is refused.
    pub fn edit(&mut self, name: &str, change: AccountChange, today: &str) -> Result<Vec<String>> {
        self.check_version()?;
        let name = account_name(name)?;
        let Some(a) = self.accounts.iter_mut().find(|a| a.name == name) else {
            bail!("No account named `{name}`; `stockwise continuity list` shows them");
        };
        let mut next = a.clone();
        let notes = next.apply(change)?;
        next.updated = Some(today.to_string());
        *a = next;
        self.version = FORMAT_VERSION;
        Ok(notes)
    }

    pub fn remove(&mut self, name: &str) -> Result<Account> {
        self.check_version()?;
        let name = account_name(name)?;
        let Some(i) = self.accounts.iter().position(|a| a.name == name) else {
            bail!("No account named `{name}`; `stockwise continuity list` shows them");
        };
        self.version = FORMAT_VERSION;
        Ok(self.accounts.remove(i))
    }

    /// Change the household fields. Nothing changes if any field is refused.
    pub fn set_household(&mut self, change: HouseholdChange) -> Result<()> {
        self.check_version()?;
        let mut h = self.household.clone();
        let set = |slot: &mut Option<String>, flag: &str, value: Option<String>| -> Result<()> {
            if let Some(v) = value {
                *slot = input_text(flag, &v, MAX_FIELD)?;
            }
            Ok(())
        };
        set(&mut h.executor, "--executor", change.executor)?;
        set(&mut h.tax_adviser, "--tax-adviser", change.tax_adviser)?;
        set(
            &mut h.backup_location,
            "--backup-location",
            change.backup_location,
        )?;
        set(
            &mut h.passphrase_location,
            "--passphrase-location",
            change.passphrase_location,
        )?;
        self.household = h;
        self.version = FORMAT_VERSION;
        Ok(())
    }

    /// Every field made safe to show, for a file that may have been edited
    /// by hand: secrets removed, account ids and long numbers masked.
    pub fn sanitized(&self) -> Self {
        let opt = |s: &Option<String>| s.as_deref().map(safe_text).filter(|s| !s.is_empty());
        Self {
            version: self.version,
            household: Household {
                executor: opt(&self.household.executor),
                tax_adviser: opt(&self.household.tax_adviser),
                backup_location: opt(&self.household.backup_location),
                passphrase_location: opt(&self.household.passphrase_location),
            },
            accounts: self
                .accounts
                .iter()
                .map(|a| Account {
                    name: safe_text(&a.name),
                    institution: safe_text(&a.institution),
                    account_masked_id: a
                        .account_masked_id
                        .as_deref()
                        .and_then(|id| mask_account_id(id).ok()),
                    jurisdiction: opt(&a.jurisdiction),
                    wrapper_type: opt(&a.wrapper_type),
                    nominee_or_beneficiary_registered: a.nominee_or_beneficiary_registered,
                    contact_or_claim_notes: opt(&a.contact_or_claim_notes),
                    portfolio: opt(&a.portfolio),
                    lot_account: opt(&a.lot_account),
                    updated: opt(&a.updated),
                })
                .collect(),
        }
    }
}

impl Account {
    fn apply(&mut self, c: AccountChange) -> Result<Vec<String>> {
        let mut notes = Vec::new();
        if let Some(i) = c.institution {
            match input_text("--institution", &i, MAX_FIELD)? {
                Some(v) => self.institution = v,
                None => bail!("--institution cannot be empty"),
            }
        }
        if let Some(id) = c.account_id {
            if id.trim().is_empty() {
                self.account_masked_id = None;
            } else {
                let masked = mask_account_id(&id)?;
                notes.push(format!(
                    "Account id stored as {masked}: only the last 4 digits are kept."
                ));
                self.account_masked_id = Some(masked);
            }
        }
        if let Some(j) = c.jurisdiction {
            self.jurisdiction = input_text("--jurisdiction", &j, MAX_SHORT)?.map(|j| {
                if j.len() <= 3 && j.chars().all(|c| c.is_ascii_alphabetic()) {
                    j.to_ascii_uppercase()
                } else {
                    j
                }
            });
        }
        if let Some(w) = c.wrapper_type {
            self.wrapper_type = input_text("--wrapper", &w, MAX_SHORT)?;
        }
        if let Some(n) = c.nominee {
            self.nominee_or_beneficiary_registered = n;
        }
        if let Some(n) = c.notes {
            self.contact_or_claim_notes = input_text("--notes", &n, MAX_NOTE)?;
        }
        match c.portfolio {
            Some(None) => {
                self.portfolio = None;
                self.lot_account = None;
            }
            Some(Some(p)) => self.portfolio = Some(portfolio_key(&p)?),
            None => {}
        }
        if let Some(k) = c.lot_account {
            let k = k.trim();
            self.lot_account = if k.is_empty() {
                None
            } else {
                Some(lot_account_key(k)?)
            };
        }
        if self.lot_account.is_some() && self.portfolio.is_none() {
            bail!("--lot-account needs --link-portfolio: it names lots inside a portfolio");
        }
        Ok(notes)
    }
}

/// An account's command-line name: letters, digits, `-` or `_`, lower case.
pub fn account_name(name: &str) -> Result<String> {
    let n = name.trim();
    let ok = !n.is_empty()
        && n.len() <= 40
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok {
        bail!(
            "Invalid account name '{}': use letters, digits, '-' or '_' (up to 40 characters), \
             such as `zerodha` or `vanguard-ira`",
            crate::display::clean(name)
        );
    }
    Ok(n.to_lowercase())
}

/// `default` or a named portfolio, as accounts store it.
fn portfolio_key(name: &str) -> Result<String> {
    Ok(crate::portfolio::normalize_name(Some(name))?.unwrap_or_else(|| "default".into()))
}

/// A lot account key (`zerodha`, `groww`), lower case.
fn lot_account_key(key: &str) -> Result<String> {
    let ok = key.len() <= 40
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!(
            "Invalid lot account '{}': use the account key lots are saved under, such as \
             `zerodha` or `groww` (`stockwise portfolio lots` shows them)",
            crate::display::clean(key)
        );
    }
    Ok(key.to_lowercase())
}

// ── Masking and secrets ──

/// The stored form of an account number or id: its last 4 digits behind
/// [`MASK`] (`••••1234`). Every other character is dropped, so a full
/// number never reaches the file. An id without a digit is refused: give
/// the last digits instead.
pub fn mask_account_id(id: &str) -> Result<String> {
    let digits: Vec<char> = id.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() {
        bail!(
            "The account id has no digits. Give its last 4 digits; only those are kept, as {MASK}1234."
        );
    }
    let tail: String = digits[digits.len().saturating_sub(4)..].iter().collect();
    Ok(format!("{MASK}{tail}"))
}

/// Words that, followed by `:` or `=` and a value, mark a secret.
const SECRET_KEYS: &[&str] = &[
    "password",
    "passwd",
    "passcode",
    "passphrase",
    "pwd",
    "pin",
    "mpin",
    "tpin",
    "otp",
    "totp",
    "2fa",
    "mfa",
    "secret",
    "token",
    "api key",
    "api_key",
    "api-key",
    "apikey",
    "access key",
    "access_key",
    "private key",
    "private_key",
    "seed",
    "seed phrase",
    "recovery phrase",
    "mnemonic",
    "cvv",
    "cvc",
    "auth code",
];

/// Prefixes of well-known API keys and tokens (compared in lower case).
const TOKEN_PREFIXES: &[&str] = &[
    "sk-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "pk_live_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "akia",
    "asia",
    "aiza",
    "eyj",
    "hf_",
];

/// Why `text` looks like it holds a secret, or `None`: a `password: ...`
/// style assignment, an environment variable (`NAME_KEY=value`), a private
/// key block, a well-known token prefix, or a long random-looking string.
pub fn secret_reason(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    if lower.contains("-----begin") {
        return Some("a private key");
    }
    for key in SECRET_KEYS {
        for (i, _) in lower.match_indices(key) {
            if lower[..i]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
            {
                continue;
            }
            let rest = &lower[i + key.len()..];
            if rest.chars().next().is_some_and(char::is_alphanumeric) {
                continue;
            }
            let rest = rest.trim_start();
            let Some(value) = rest.strip_prefix(':').or_else(|| rest.strip_prefix('=')) else {
                continue;
            };
            if value.trim_start().chars().next().is_some() {
                return Some("a password, PIN or key");
            }
        }
    }
    for word in text.split_whitespace() {
        let w = word.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | '`'
            )
        });
        if let Some((name, value)) = w.split_once('=')
            && is_env_name(name)
            && !value.is_empty()
        {
            return Some("an environment variable");
        }
        if looks_like_token(w) {
            return Some("an API key or token");
        }
    }
    None
}

/// `STOCKWISE_BACKUP_PASSPHRASE`, `OPENAI_API_KEY`: upper case with an
/// underscore.
fn is_env_name(name: &str) -> bool {
    let name = name.strip_prefix("export ").unwrap_or(name);
    name.len() >= 3
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.contains('_')
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// A well-known token prefix, or a long string that switches between
/// letters and digits often (a random key), not a path, date or reference.
fn looks_like_token(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    if word.len() >= 16
        && word.chars().any(|c| c.is_ascii_digit())
        && TOKEN_PREFIXES.iter().any(|p| lower.starts_with(p))
    {
        return true;
    }
    word.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '=')))
        .any(|seg| {
            if seg.len() < 24 {
                return false;
            }
            let letters = seg.chars().filter(char::is_ascii_alphabetic).count();
            let digits = seg.chars().filter(char::is_ascii_digit).count();
            let mut switches = 0;
            let mut prev: Option<bool> = None;
            for c in seg.chars().filter(char::is_ascii_alphanumeric) {
                let d = c.is_ascii_digit();
                if prev.is_some_and(|p| p != d) {
                    switches += 1;
                }
                prev = Some(d);
            }
            letters >= 4 && digits >= 4 && switches >= 6
        })
}

/// Byte ranges of the numbers in `text` with 9 or more digits: account,
/// card or ID numbers. Groups of 3 or more digits joined by one space or
/// dash count as one number (`1234 5678 9012`); dates (`2026-01-15`) do
/// not join. A phone number written with a leading `+` is left alone.
pub fn long_numbers(text: &str) -> Vec<std::ops::Range<usize>> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let phone = i > 0 && b[i - 1] == b'+';
        let start = i;
        let mut digits = 0;
        let mut j = i;
        loop {
            let group = j;
            while j < b.len() && b[j].is_ascii_digit() {
                j += 1;
            }
            let len = j - group;
            digits += len;
            if j + 1 < b.len() && matches!(b[j], b' ' | b'-') && b[j + 1].is_ascii_digit() {
                let mut k = j + 1;
                while k < b.len() && b[k].is_ascii_digit() {
                    k += 1;
                }
                let next = k - (j + 1);
                if phone || (len >= 3 && next >= 3) {
                    j += 1;
                    continue;
                }
            }
            break;
        }
        if !phone && digits >= 9 {
            out.push(start..j);
        }
        i = j;
    }
    out
}

/// `text` with every [`long_numbers`] run cut to its last 4 digits.
pub fn mask_long_numbers(text: &str) -> String {
    let spans = long_numbers(text);
    if spans.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for r in spans {
        out.push_str(&text[last..r.start]);
        let digits: String = text[r.clone()]
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        out.push_str(MASK);
        out.push_str(&digits[digits.len() - 4..]);
        last = r.end;
    }
    out.push_str(&text[last..]);
    out
}

/// Free text from the command line: trimmed, without control characters,
/// `None` when empty. Refused when it is too long, looks like a secret, or
/// holds a long number (an account or card number belongs in
/// `--account-id`, which keeps only its last 4 digits).
pub fn input_text(flag: &str, value: &str, max: usize) -> Result<Option<String>> {
    let v = crate::display::clean(value).trim().to_string();
    if v.is_empty() {
        return Ok(None);
    }
    if v.chars().count() > max {
        bail!("{flag} is longer than {max} characters");
    }
    if let Some(why) = secret_reason(&v) {
        bail!(
            "{flag} looks like it holds {why}. The dossier never keeps secrets: write where a \
             secret is kept (\"in the family password manager\"), not the secret itself."
        );
    }
    if !long_numbers(&v).is_empty() {
        bail!(
            "{flag} holds a long number (an account, card or ID number?). Give the account \
             number with --account-id, which keeps only its last 4 digits, and write phone \
             numbers with their country code (+91 98765 43210)."
        );
    }
    Ok(Some(v))
}

/// Text from the file made safe to show or print: without control
/// characters, replaced when it looks like a secret, long numbers masked.
pub fn safe_text(value: &str) -> String {
    let v = crate::display::clean(value).trim().to_string();
    if let Some(why) = secret_reason(&v) {
        return format!("[removed: looked like {why}]");
    }
    mask_long_numbers(&v)
}

// ── Holdings ──

/// What kind of holding, for the allocation tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetKind {
    Equity,
    Etf,
    MutualFund,
    GoldBond,
    Crypto,
    Other,
}

impl AssetKind {
    pub fn of(symbol: &str) -> Self {
        use crate::market::AssetClass;
        if crate::offmarket::is_fund(symbol) {
            return Self::MutualFund;
        }
        if crate::offmarket::is_sgb(symbol) {
            return Self::GoldBond;
        }
        match AssetClass::of(symbol) {
            AssetClass::Crypto => Self::Crypto,
            AssetClass::Stock if crate::xray::is_known_etf(symbol) => Self::Etf,
            AssetClass::Stock => Self::Equity,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Equity => "Shares",
            Self::Etf => "ETFs",
            Self::MutualFund => "Mutual funds",
            Self::GoldBond => "Gold bonds",
            Self::Crypto => "Crypto",
            Self::Other => "Other",
        }
    }
}

/// Shares of a US company (or US-listed fund) by their symbol: a bare US
/// ticker such as `AAPL`, `BRK-B` or `VOO`. US estate tax treats them as
/// US-situated wherever the account is. ADRs of non-US companies and
/// US-listed funds domiciled abroad may not be; the check says so.
pub fn is_us_situs(symbol: &str) -> bool {
    let s = symbol.trim();
    !s.is_empty()
        && !s.contains(['.', ':', '=', '^'])
        && crate::market::AssetClass::of(s) == crate::market::AssetClass::Stock
        && !crate::offmarket::is_off_market(s)
        && crate::market::exchange_of(s).is_none()
        && crate::portfolio::symbol_currency(s) == Some("USD")
}

/// The last price stored on this computer for a symbol, in the currency it
/// is quoted in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CachedPrice {
    pub price: f64,
    pub as_of: NaiveDate,
}

/// One holding's lots in one broker account.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Position {
    pub portfolio: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lot_account: Option<String>,
    pub symbol: String,
    pub kind: AssetKind,
    /// Major currency (`GBP` for a London price in pence); `unknown` when
    /// the symbol does not say.
    pub currency: String,
    pub quantity: f64,
    /// What was paid, in minor units.
    #[serde(skip)]
    pub cost_minor: i64,
    /// At the last cached price, else at cost, in minor units.
    #[serde(skip)]
    pub value_minor: i64,
    /// The day of the cached price; `None` when valued at cost.
    pub priced_on: Option<NaiveDate>,
    pub us_situs: bool,
}

/// One portfolio's positions.
#[derive(Debug, Clone, PartialEq)]
pub struct Book {
    /// `default` or the portfolio's name.
    pub name: String,
    pub positions: Vec<Position>,
}

/// The default portfolio (when its file exists) and every named one in
/// `data_dir`, read without writing anything.
pub fn read_portfolios(data_dir: &Path) -> Result<Vec<(String, Portfolio)>> {
    let mut out = Vec::new();
    let default = data_dir.join(crate::portfolio::file_name(None));
    if default.is_file() {
        out.push(("default".to_string(), Portfolio::read_only(&default)?));
    }
    let dir = data_dir.join("portfolios");
    let mut names = Vec::new();
    match std::fs::read_dir(&dir) {
        Ok(entries) => {
            for e in entries.flatten() {
                let file = e.file_name().to_string_lossy().to_string();
                if let Some(stem) = file.strip_suffix(".json")
                    && crate::portfolio::validate_name(stem).is_ok()
                    && !stem.eq_ignore_ascii_case("default")
                {
                    names.push(stem.to_string());
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("Cannot list {}", dir.display())),
    }
    names.sort();
    for n in names {
        let p = Portfolio::read_only(&dir.join(format!("{n}.json")))?;
        out.push((n.to_lowercase(), p));
    }
    Ok(out)
}

/// A portfolio's open lots as positions, one per holding and broker
/// account, valued at the cached price when there is one, else at cost.
pub fn book(name: &str, p: &Portfolio, price: &dyn Fn(&str) -> Option<CachedPrice>) -> Book {
    let mut positions = Vec::new();
    for h in &p.holdings {
        let mut by_account: BTreeMap<Option<String>, (f64, f64)> = BTreeMap::new();
        for lot in h.lots.iter().filter(|l| l.qty > 0.0) {
            let e = by_account
                .entry(lot.account_key().map(str::to_lowercase))
                .or_default();
            e.0 += lot.qty;
            e.1 += lot.cost();
        }
        let quote = crate::portfolio::symbol_currency(&h.symbol);
        let major = |amount: f64| match quote {
            Some(q) => crate::market::to_major(amount, q),
            None => (amount, "unknown".to_string()),
        };
        let cached = price(&h.symbol).filter(|c| c.price.is_finite() && c.price > 0.0);
        for (account, (qty, cost)) in by_account {
            let (cost, currency) = major(cost);
            let value = cached.map(|c| major(c.price * qty).0);
            positions.push(Position {
                portfolio: name.to_string(),
                lot_account: account,
                symbol: h.symbol.clone(),
                kind: AssetKind::of(&h.symbol),
                currency,
                quantity: qty,
                cost_minor: money::to_minor(cost),
                value_minor: money::to_minor(value.unwrap_or(cost)),
                priced_on: cached.filter(|_| value.is_some()).map(|c| c.as_of),
                us_situs: is_us_situs(&h.symbol),
            });
        }
    }
    Book {
        name: name.to_string(),
        positions,
    }
}

/// The account a position belongs to: the one that links its portfolio and
/// lot account, else the one that links the whole portfolio. Each position
/// has at most one owner, so nothing is counted twice.
pub fn owner(accounts: &[Account], p: &Position) -> Option<usize> {
    let links = |a: &Account| a.portfolio.as_deref() == Some(p.portfolio.as_str());
    if let Some(key) = &p.lot_account
        && let Some(i) = accounts
            .iter()
            .position(|a| links(a) && a.lot_account.as_deref() == Some(key.as_str()))
    {
        return Some(i);
    }
    accounts
        .iter()
        .position(|a| links(a) && a.lot_account.is_none())
}

/// One currency and asset kind of an allocation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Slice {
    pub currency: String,
    pub kind: AssetKind,
    /// Distinct symbols.
    pub holdings: usize,
    #[serde(skip)]
    pub cost_minor: i64,
    #[serde(skip)]
    pub value_minor: i64,
    /// Share of the value in this currency, in percent.
    pub share_pct: f64,
}

/// Positions grouped by currency and asset kind, largest first within each
/// currency. Shares are within a currency: amounts in different currencies
/// are never added up (no exchange rate is fetched).
pub fn allocation<'a>(positions: impl IntoIterator<Item = &'a Position>) -> Vec<Slice> {
    let mut groups: BTreeMap<(String, AssetKind), (Vec<&str>, i64, i64)> = BTreeMap::new();
    for p in positions {
        let g = groups.entry((p.currency.clone(), p.kind)).or_default();
        if !g.0.contains(&p.symbol.as_str()) {
            g.0.push(&p.symbol);
        }
        g.1 += p.cost_minor;
        g.2 += p.value_minor;
    }
    let mut totals: BTreeMap<String, i64> = BTreeMap::new();
    for ((cur, _), (_, _, v)) in &groups {
        *totals.entry(cur.clone()).or_default() += v;
    }
    let mut out: Vec<Slice> = groups
        .into_iter()
        .map(|((currency, kind), (symbols, cost, value))| {
            let total = totals[&currency];
            Slice {
                share_pct: if total > 0 {
                    value as f64 / total as f64 * 100.0
                } else {
                    0.0
                },
                currency,
                kind,
                holdings: symbols.len(),
                cost_minor: cost,
                value_minor: value,
            }
        })
        .collect();
    out.sort_by(|a, b| {
        a.currency
            .cmp(&b.currency)
            .then(b.value_minor.cmp(&a.value_minor))
            .then(a.kind.cmp(&b.kind))
    });
    out
}

/// `12,34,567` (INR) or `72,345` with its currency code, in whole units.
pub fn amount(minor: i64, currency: &str) -> String {
    let whole = format!("{:.0}", money::from_minor(minor));
    let grouped = crate::display::group_number(&whole, currency == "INR");
    if currency == "unknown" {
        format!("{grouped} (currency unknown)")
    } else {
        format!("{currency} {grouped}")
    }
}

// ── Check ──

/// How one check came out (as `doctor` reports it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Info,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    Accounts,
    Nominee,
    PortfolioLink,
    Coverage,
    UsEstateTax,
    Household,
}

/// One line of `continuity check`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Finding {
    pub rule: Rule,
    pub status: Status,
    /// The account or portfolio it is about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// A US-situated holding counted by the estate-tax check.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsHolding {
    pub portfolio: String,
    pub symbol: String,
    pub value_usd: f64,
    /// `None`: valued at cost (no cached price).
    pub priced_on: Option<NaiveDate>,
}

/// The US estate-tax exposure of a non-US person.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsEstate {
    /// `[profile] residence`: `in`, `us` or `uk`; `None` when not set.
    pub residence: Option<&'static str>,
    /// Whether the USD 60,000 threshold applies: `None` when the residence
    /// is not set.
    pub applies: Option<bool>,
    pub us_situs_usd: f64,
    pub threshold_usd: f64,
    /// Above the threshold (not at it).
    pub exceeds: bool,
    pub holdings: Vec<UsHolding>,
    /// Holdings valued at cost, with no cached price.
    pub valued_at_cost: usize,
}

/// `continuity check`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Report {
    /// No check failed.
    pub ok: bool,
    /// Checks that warned or failed.
    pub problems: usize,
    pub accounts: usize,
    pub checks: Vec<Finding>,
    pub us_estate: UsEstate,
    pub disclaimer: &'static str,
}

fn residence_code(c: Country) -> &'static str {
    match c {
        Country::India => "in",
        Country::Us => "us",
        Country::Uk => "uk",
        Country::Ca => "ca",
    }
}

/// Run every rule. `show_amounts` false keeps amounts out of the text (for
/// `export --redact-amounts`).
pub fn check(
    c: &Continuity,
    books: &[Book],
    residence: Option<Country>,
    show_amounts: bool,
) -> Report {
    let c = c.sanitized();
    let mut checks = Vec::new();
    let finding =
        |rule, status, subject: Option<String>, detail: String, fix: Option<String>| Finding {
            rule,
            status,
            subject,
            detail,
            fix,
        };

    if c.accounts.is_empty() {
        checks.push(finding(
            Rule::Accounts,
            Status::Warn,
            None,
            "No accounts recorded yet, so the dossier cannot say where anything is.".into(),
            Some(
                "stockwise continuity add NAME --institution \"...\" --nominee yes|no \
                 --link-portfolio default"
                    .into(),
            ),
        ));
    }
    for a in &c.accounts {
        let who = format!("{} ({})", a.institution, a.name);
        checks.push(if a.nominee_or_beneficiary_registered {
            finding(
                Rule::Nominee,
                Status::Ok,
                Some(a.name.clone()),
                format!("{who}: nominee or beneficiary registered"),
                None,
            )
        } else {
            finding(
                Rule::Nominee,
                Status::Fail,
                Some(a.name.clone()),
                format!(
                    "{who}: no nominee or beneficiary registered. Without one, the family \
                     usually needs a succession certificate, probate or a court order to claim."
                ),
                Some(format!(
                    "register one with {}, then `stockwise continuity edit {} --nominee yes`",
                    a.institution, a.name
                )),
            )
        });
    }
    for a in &c.accounts {
        if let Some(p) = &a.portfolio
            && !books.iter().any(|b| &b.name == p)
        {
            checks.push(finding(
                Rule::PortfolioLink,
                Status::Warn,
                Some(a.name.clone()),
                format!(
                    "{} links portfolio `{p}`, which has no file in this data directory",
                    a.name
                ),
                Some(format!(
                    "stockwise continuity edit {} --link-portfolio NAME   (or --unlink-portfolio)",
                    a.name
                )),
            ));
        }
    }
    for b in books.iter().filter(|b| !b.positions.is_empty()) {
        let loose: Vec<&Position> = b
            .positions
            .iter()
            .filter(|p| owner(&c.accounts, p).is_none())
            .collect();
        if loose.is_empty() {
            checks.push(finding(
                Rule::Coverage,
                Status::Ok,
                Some(b.name.clone()),
                format!(
                    "Portfolio `{}`: every holding is linked to an account",
                    b.name
                ),
                None,
            ));
            continue;
        }
        let mut keys: Vec<String> = loose
            .iter()
            .map(|p| p.lot_account.clone().unwrap_or_else(|| "none".into()))
            .collect();
        keys.sort();
        keys.dedup();
        let mut symbols: Vec<&str> = loose.iter().map(|p| p.symbol.as_str()).collect();
        symbols.sort();
        symbols.dedup();
        let lot_flag = match keys.as_slice() {
            [k] if k != "none" => format!(" --lot-account {k}"),
            _ => String::new(),
        };
        checks.push(finding(
            Rule::Coverage,
            Status::Warn,
            Some(b.name.clone()),
            format!(
                "Portfolio `{}`: {} holding(s) are not linked to any account (lot accounts: {})",
                b.name,
                symbols.len(),
                keys.join(", ")
            ),
            Some(format!(
                "stockwise continuity add NAME --institution \"...\" --link-portfolio {}{lot_flag}",
                b.name
            )),
        ));
    }

    // US estate tax on US-situated shares.
    let mut us: BTreeMap<(String, String), (i64, Option<NaiveDate>)> = BTreeMap::new();
    for p in books.iter().flat_map(|b| &b.positions) {
        if p.us_situs && p.currency == "USD" {
            let e = us
                .entry((p.portfolio.clone(), p.symbol.clone()))
                .or_insert((0, p.priced_on));
            e.0 += p.value_minor;
            if p.priced_on.is_none() {
                e.1 = None;
            }
        }
    }
    let total: i64 = us.values().map(|v| v.0).sum();
    let exceeds = total > US_SITUS_THRESHOLD_CENTS;
    let at_cost = us.values().filter(|v| v.1.is_none()).count();
    let valued = if at_cost == 0 {
        "valued at the last cached prices".to_string()
    } else if at_cost == us.len() {
        "valued at cost: no cached prices".to_string()
    } else {
        format!("valued at the last cached prices, {at_cost} at cost")
    };
    let worth = if show_amounts {
        format!("worth about {} ", amount(total, "USD"))
    } else {
        String::new()
    };
    let caveat = "ADRs of non-US companies and US-listed funds domiciled abroad may not count; \
                  a treaty (US-UK, for one) can change the threshold.";
    let applies = residence.map(|r| r != Country::Us);
    let (status, detail, fix) = if total == 0 {
        (
            Status::Ok,
            "No US-situated shares in the local portfolios.".to_string(),
            None,
        )
    } else if !exceeds {
        (
            Status::Ok,
            format!(
                "US-situated shares {worth}({valued}) are not above the USD 60,000 threshold \
                 for non-US persons."
            ),
            None,
        )
    } else {
        match residence {
            None => (
                Status::Warn,
                format!(
                    "US-situated shares {worth}({valued}) are above USD 60,000. If you are not a \
                     US person, US estate tax (IRC 2101-2108) can apply to them; your tax \
                     residence is not set, so StockWise does not guess."
                ),
                Some("stockwise profile set --residence in   (or us, uk)".to_string()),
            ),
            Some(Country::Us) => (
                Status::Info,
                format!(
                    "US-situated shares {worth}({valued}): the USD 60,000 threshold is for non-US \
                     persons; your residence is the US."
                ),
                None,
            ),
            Some(r) => (
                Status::Fail,
                format!(
                    "US-situated shares {worth}({valued}) are above the USD 60,000 US estate-tax \
                     threshold for non-US persons (IRC 2101-2108; residence: {}). The estate may \
                     need to file Form 706-NA. {caveat}",
                    r.name()
                ),
                Some(
                    "ask a cross-border tax adviser about the exposure (US-domiciled shares vs \
                     funds domiciled outside the US)"
                        .to_string(),
                ),
            ),
        }
    };
    checks.push(finding(Rule::UsEstateTax, status, None, detail, fix));

    let h = &c.household;
    for (missing, what, flag) in [
        (
            h.executor.is_none(),
            "No executor or trusted person named.",
            "--executor \"Name, phone\"",
        ),
        (
            h.tax_adviser.is_none(),
            "No tax adviser or CA contact recorded.",
            "--tax-adviser \"Name, firm, phone\"",
        ),
        (
            h.backup_location.is_none(),
            "Where the encrypted backup is kept is not recorded.",
            "--backup-location \"...\"",
        ),
        (
            h.passphrase_location.is_none(),
            "Where the backup passphrase is kept is not recorded.",
            "--passphrase-location \"...\"",
        ),
    ] {
        if missing {
            checks.push(finding(
                Rule::Household,
                Status::Info,
                None,
                what.to_string(),
                Some(format!("stockwise continuity household {flag}")),
            ));
        }
    }

    let problems = checks
        .iter()
        .filter(|f| matches!(f.status, Status::Warn | Status::Fail))
        .count();
    Report {
        ok: !checks.iter().any(|f| f.status == Status::Fail),
        problems,
        accounts: c.accounts.len(),
        checks,
        us_estate: UsEstate {
            residence: residence.map(residence_code),
            applies,
            us_situs_usd: money::from_minor(total),
            threshold_usd: money::from_minor(US_SITUS_THRESHOLD_CENTS),
            exceeds,
            holdings: us
                .into_iter()
                .map(|((portfolio, symbol), (v, d))| UsHolding {
                    portfolio,
                    symbol,
                    value_usd: money::from_minor(v),
                    priced_on: d,
                })
                .collect(),
            valued_at_cost: at_cost,
        },
        disclaimer: DISCLAIMER,
    }
}

/// The nominee red flags for `portfolio checkup`, one line per account.
pub fn nominee_flags(c: &Continuity) -> Vec<String> {
    c.sanitized()
        .accounts
        .iter()
        .filter(|a| !a.nominee_or_beneficiary_registered)
        .map(|a| {
            format!(
                "{} ({}): no nominee or beneficiary registered",
                a.institution, a.name
            )
        })
        .collect()
}

// ── Dossier ──

/// The format `continuity export` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DossierFormat {
    /// Markdown (.md)
    #[value(alias = "markdown")]
    Md,
    /// Printable HTML with inline styles (.html)
    #[value(alias = "htm")]
    Html,
}

impl DossierFormat {
    /// From the output file's extension: `.html`/`.htm` is HTML, anything
    /// else Markdown.
    pub fn from_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("html" | "htm") => Self::Html,
            _ => Self::Md,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Md => "md",
            Self::Html => "html",
        }
    }
}

/// One account and what StockWise holds for it.
#[derive(Debug, Clone, PartialEq)]
pub struct AccountPage {
    pub account: Account,
    pub holdings: usize,
    pub slices: Vec<Slice>,
}

/// Holdings of a portfolio that no account links.
#[derive(Debug, Clone, PartialEq)]
pub struct Unlinked {
    pub portfolio: String,
    pub holdings: usize,
    pub slices: Vec<Slice>,
}

/// Everything a dossier shows, already sanitized.
#[derive(Debug, Clone, PartialEq)]
pub struct Dossier {
    pub prepared: NaiveDate,
    pub redact_amounts: bool,
    pub household: Household,
    pub accounts: Vec<AccountPage>,
    pub unlinked: Vec<Unlinked>,
    pub allocation: Vec<Slice>,
    pub report: Report,
    /// The newest cached price used.
    pub latest_price: Option<NaiveDate>,
    /// Positions valued at cost (no cached price).
    pub at_cost: usize,
}

/// Build the dossier from the metadata and the portfolios.
pub fn dossier(
    c: &Continuity,
    books: &[Book],
    residence: Option<Country>,
    prepared: NaiveDate,
    redact_amounts: bool,
) -> Dossier {
    let report = check(c, books, residence, !redact_amounts);
    let c = c.sanitized();
    let all: Vec<&Position> = books.iter().flat_map(|b| &b.positions).collect();
    let distinct = |ps: &[&Position]| {
        let mut s: Vec<(&str, &str)> = ps
            .iter()
            .map(|p| (p.portfolio.as_str(), p.symbol.as_str()))
            .collect();
        s.sort();
        s.dedup();
        s.len()
    };
    let accounts = c
        .accounts
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let mine: Vec<&Position> = all
                .iter()
                .copied()
                .filter(|p| owner(&c.accounts, p) == Some(i))
                .collect();
            AccountPage {
                account: a.clone(),
                holdings: distinct(&mine),
                slices: allocation(mine.iter().copied()),
            }
        })
        .collect();
    let unlinked = books
        .iter()
        .filter_map(|b| {
            let loose: Vec<&Position> = b
                .positions
                .iter()
                .filter(|p| owner(&c.accounts, p).is_none())
                .collect();
            (!loose.is_empty()).then(|| Unlinked {
                portfolio: b.name.clone(),
                holdings: distinct(&loose),
                slices: allocation(loose.iter().copied()),
            })
        })
        .collect();
    Dossier {
        prepared,
        redact_amounts,
        household: c.household.clone(),
        accounts,
        unlinked,
        allocation: allocation(all.iter().copied()),
        report,
        latest_price: all.iter().filter_map(|p| p.priced_on).max(),
        at_cost: all.iter().filter(|p| p.priced_on.is_none()).count(),
    }
}

/// One step of the restore instructions. `before` and `after` are fixed
/// Markdown (code in backticks); `kept` is the user's own text, escaped
/// when it is rendered.
struct Step {
    before: &'static str,
    kept: Option<String>,
    after: &'static str,
    command: Option<&'static str>,
}

fn restore_steps(h: &Household) -> Vec<Step> {
    let step = |before, after, command| Step {
        before,
        kept: None,
        after,
        command,
    };
    vec![
        step(
            "Install StockWise on any macOS, Linux or Windows computer. Every way to install it \
             is listed at https://github.com/iamsaquib8/stockwise/blob/main/docs/install.md; on \
             macOS and Linux it is one line:",
            "",
            Some(
                "curl -fsSL https://raw.githubusercontent.com/iamsaquib8/stockwise/main/install.sh | sh",
            ),
        ),
        Step {
            before: "Find the encrypted backup file (its name ends in `.swbak`).",
            kept: h.backup_location.clone(),
            after: if h.backup_location.is_some() {
                ""
            } else {
                " Where it is kept is not recorded here; look for files named \
                 `stockwise-YYYY-MM-DD.swbak`."
            },
            command: None,
        },
        Step {
            before: "Find the backup passphrase.",
            kept: h.passphrase_location.clone(),
            after: if h.passphrase_location.is_some() {
                " Without it the backup cannot be opened, and it cannot be recovered."
            } else {
                " Where it is kept is not recorded here. Without it the backup cannot be \
                 opened, and it cannot be recovered."
            },
            command: None,
        },
        step(
            "Optional: choose where the data goes. By default StockWise uses \
             `~/Library/Application Support/stockwise` (macOS), `~/.local/share/stockwise` \
             (Linux) or `%LOCALAPPDATA%\\stockwise` (Windows); set the `STOCKWISE_HOME` \
             environment variable to use another folder. The restore prints the folder it uses.",
            "",
            None,
        ),
        step(
            "Check the backup without changing anything. It asks for the passphrase (hidden), \
             checks the whole file, and lists each file as add, replace or same. A wrong \
             passphrase or a damaged file stops here, before anything is written.",
            "",
            Some("stockwise backup restore PATH/TO/FILE.swbak --dry-run"),
        ),
        step(
            "Restore it. Every file it replaces is first copied to `<file>.bak`, and the restore \
             is all or nothing: if one file cannot be written, the folder is put back as it was.",
            "",
            Some("stockwise backup restore PATH/TO/FILE.swbak"),
        ),
        step(
            "See the restored portfolios. `stockwise portfolio` shows them with current prices, \
             and `stockwise continuity export` prints a fresh copy of this dossier.",
            "",
            Some("stockwise portfolio list"),
        ),
        step(
            "For scripts only: the passphrase can also come from an open file descriptor \
             (`--passphrase-fd N`) or the `STOCKWISE_BACKUP_PASSPHRASE` environment variable.",
            "",
            None,
        ),
    ]
}

/// What the dossier and the backup never hold (fixed Markdown).
const NOT_INCLUDED: &[&str] = &[
    "Passwords, PINs, OTP or TOTP seeds, API keys, broker session tokens and the backup \
     passphrase. Keep them in a password manager.",
    "Full account numbers: only the last 4 digits are shown. The institution's statements have \
     the full number.",
    "Broker logins and notification secrets (Telegram, Slack, email), which are not in the \
     backup either. The holdings show without them; connect a broker again through the \
     broker's own process.",
];

/// Fixed Markdown (only `code` spans) as HTML.
fn html_inline(trusted: &str) -> String {
    let mut out = String::new();
    for (i, part) in trusted.split('`').enumerate() {
        if i % 2 == 1 {
            let _ = write!(out, "<code>{}</code>", esc(part));
        } else {
            out.push_str(&esc(part));
        }
    }
    out
}

fn nominee_word(a: &Account) -> &'static str {
    if a.nominee_or_beneficiary_registered {
        "Registered"
    } else {
        "NOT registered"
    }
}

fn holds(a: &Account) -> String {
    match (&a.portfolio, &a.lot_account) {
        (Some(p), Some(k)) => format!("portfolio {p}, lots in {k}"),
        (Some(p), None) => format!("portfolio {p}"),
        _ => "not linked".to_string(),
    }
}

fn basis_note(d: &Dossier) -> String {
    let mut s = match d.latest_price {
        Some(day) => format!(
            "Values use the last prices cached on this computer (newest {day}), not live prices."
        ),
        None => "No prices are cached on this computer, so values are at cost.".to_string(),
    };
    if d.latest_price.is_some() && d.at_cost > 0 {
        let _ = write!(
            s,
            " {} holding(s) with no cached price are at cost.",
            d.at_cost
        );
    }
    s.push_str(" Amounts in different currencies are not converted or added up.");
    s
}

fn flag_label(s: Status) -> Option<&'static str> {
    match s {
        Status::Fail => Some("Red flag"),
        Status::Warn => Some("To do"),
        Status::Info => Some("Note"),
        Status::Ok => None,
    }
}

/// Markdown text: characters that would format, link or break a table
/// cell are escaped; line breaks become spaces.
fn md(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' | '\r' | '\t' => out.push(' '),
            '\\' | '`' | '*' | '_' | '[' | ']' | '|' | '#' | '~' | '<' | '>' | '!' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// HTML text.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            '\n' | '\r' | '\t' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn or_missing(v: &Option<String>) -> &str {
    v.as_deref().unwrap_or("Not recorded")
}

fn md_slices(s: &mut String, slices: &[Slice], redact: bool) {
    if redact {
        s.push_str(
            "| Currency | Asset class | Holdings | Share of currency |\n|---|---|---:|---:|\n",
        );
    } else {
        s.push_str(
            "| Currency | Asset class | Holdings | Cost | Approx. value | Share of currency |\n\
             |---|---|---:|---:|---:|---:|\n",
        );
    }
    for x in slices {
        if redact {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {:.1}% |",
                md(&x.currency),
                x.kind.label(),
                x.holdings,
                x.share_pct
            );
        } else {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {} | {} | {:.1}% |",
                md(&x.currency),
                x.kind.label(),
                x.holdings,
                md(&amount(x.cost_minor, &x.currency)),
                md(&amount(x.value_minor, &x.currency)),
                x.share_pct
            );
        }
    }
    s.push('\n');
}

/// The dossier as self-contained Markdown.
pub fn render_markdown(d: &Dossier) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "<!-- {MARKER} v{FORMAT_VERSION} -->");
    s.push_str("# Family continuity dossier\n\n");
    let _ = writeln!(
        s,
        "Prepared on {} with StockWise {}. It lists where the investment accounts are, who to \
         contact, and how to restore the encrypted StockWise backup. It holds **no passwords, \
         PINs, API keys, tokens or passphrases**, and account numbers show only their last 4 \
         digits.\n",
        d.prepared,
        env!("CARGO_PKG_VERSION")
    );
    if d.redact_amounts {
        s.push_str("Amounts are left out of this copy (`--redact-amounts`).\n\n");
    }

    s.push_str("## Who to contact\n\n| | |\n|---|---|\n");
    let h = &d.household;
    for (label, v) in [
        ("Executor or trusted person", &h.executor),
        ("Tax adviser or CA", &h.tax_adviser),
        ("Encrypted backup (.swbak) kept at", &h.backup_location),
        (
            "Backup passphrase kept at (never written here)",
            &h.passphrase_location,
        ),
    ] {
        let _ = writeln!(s, "| {label} | {} |", md(or_missing(v)));
    }
    s.push('\n');

    s.push_str("## Accounts\n\n");
    if d.accounts.is_empty() {
        s.push_str("No accounts recorded. Add them with `stockwise continuity add`.\n\n");
    } else {
        s.push_str(
            "| Account | Institution | Account id | Jurisdiction | Type | Nominee or beneficiary | StockWise data |\n\
             |---|---|---|---|---|---|---|\n",
        );
        for p in &d.accounts {
            let a = &p.account;
            let _ = writeln!(
                s,
                "| {} | {} | {} | {} | {} | {} | {} |",
                md(&a.name),
                md(&a.institution),
                md(a.account_masked_id.as_deref().unwrap_or("–")),
                md(a.jurisdiction.as_deref().unwrap_or("–")),
                md(a.wrapper_type.as_deref().unwrap_or("–")),
                nominee_word(a),
                md(&holds(a)),
            );
        }
        s.push('\n');
        for p in &d.accounts {
            let a = &p.account;
            let _ = writeln!(s, "### {} ({})\n", md(&a.institution), md(&a.name));
            let _ = writeln!(
                s,
                "- Contact and claim notes: {}",
                md(or_missing(&a.contact_or_claim_notes))
            );
            let _ = writeln!(s, "- Nominee or beneficiary: {}", nominee_word(a));
            if let Some(u) = &a.updated {
                let _ = writeln!(s, "- Details last updated: {}", md(u));
            }
            if p.slices.is_empty() {
                s.push_str("- Holdings in StockWise: none recorded\n\n");
            } else {
                let _ = writeln!(s, "- Holdings in StockWise: {}\n", p.holdings);
                md_slices(&mut s, &p.slices, d.redact_amounts);
            }
        }
    }

    if !d.unlinked.is_empty() {
        s.push_str("## Holdings not linked to an account\n\n");
        for u in &d.unlinked {
            let _ = writeln!(
                s,
                "Portfolio `{}`: {} holding(s).\n",
                u.portfolio.replace('`', ""),
                u.holdings
            );
            md_slices(&mut s, &u.slices, d.redact_amounts);
        }
    }

    s.push_str("## Approximate allocation\n\n");
    if d.allocation.is_empty() {
        s.push_str("No holdings recorded in StockWise.\n\n");
    } else {
        let _ = writeln!(s, "{}\n", md(&basis_note(d)));
        md_slices(&mut s, &d.allocation, d.redact_amounts);
    }

    s.push_str("## Checks\n\n");
    let passed = d
        .report
        .checks
        .iter()
        .filter(|f| f.status == Status::Ok)
        .count();
    for f in &d.report.checks {
        if let Some(label) = flag_label(f.status) {
            let _ = writeln!(s, "- **{label}:** {}", md(&f.detail));
        }
    }
    let _ = writeln!(
        s,
        "- {passed} check(s) passed. Run `stockwise continuity check` for the current state.\n"
    );

    s.push_str("## Restore the StockWise data from the backup\n\n");
    for (i, step) in restore_steps(h).iter().enumerate() {
        let kept = step
            .kept
            .as_deref()
            .map_or(String::new(), |k| format!(" It is kept at: {}.", md(k)));
        let _ = writeln!(s, "{}. {}{kept}{}", i + 1, step.before, step.after);
        if let Some(cmd) = step.command {
            let _ = writeln!(s, "\n   ```bash\n   {cmd}\n   ```");
        }
        s.push('\n');
    }

    s.push_str("## Not in this dossier\n\n");
    for line in NOT_INCLUDED {
        let _ = writeln!(s, "- {line}");
    }
    let _ = writeln!(s, "\n---\n\n{}", md(DISCLAIMER));
    s
}

fn html_slices(s: &mut String, slices: &[Slice], redact: bool) {
    s.push_str("<table><thead><tr><th>Currency</th><th>Asset class</th><th>Holdings</th>");
    if !redact {
        s.push_str("<th>Cost</th><th>Approx. value</th>");
    }
    s.push_str("<th>Share of currency</th></tr></thead><tbody>\n");
    for x in slices {
        let _ = write!(
            s,
            "<tr><td>{}</td><td>{}</td><td class=\"num\">{}</td>",
            esc(&x.currency),
            x.kind.label(),
            x.holdings
        );
        if !redact {
            let _ = write!(
                s,
                "<td class=\"num\">{}</td><td class=\"num\">{}</td>",
                esc(&amount(x.cost_minor, &x.currency)),
                esc(&amount(x.value_minor, &x.currency))
            );
        }
        let _ = writeln!(s, "<td class=\"num\">{:.1}%</td></tr>", x.share_pct);
    }
    s.push_str("</tbody></table>\n");
}

const STYLE: &str = "body{font:15px/1.5 system-ui,-apple-system,\"Segoe UI\",Roboto,sans-serif;\
color:#111;background:#fff;max-width:52rem;margin:2rem auto;padding:0 1rem}\
h1{font-size:1.6rem;margin-bottom:.25rem}\
h2{font-size:1.2rem;border-bottom:1px solid #bbb;padding-bottom:.2rem;margin-top:2rem}\
h3{font-size:1.05rem;margin-top:1.4rem}\
table{border-collapse:collapse;width:100%;margin:.5rem 0 1rem}\
th,td{border:1px solid #bbb;padding:.3rem .5rem;text-align:left;vertical-align:top}\
th{background:#f2f2f2}td.num{text-align:right;font-variant-numeric:tabular-nums}\
.note{color:#444;font-size:.92rem}.fail{color:#a00;font-weight:600}\
.warn{color:#8a5a00;font-weight:600}.info{color:#333;font-weight:600}\
code,pre{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;background:#f4f4f4}\
code{padding:0 .2rem}pre{padding:.5rem .75rem;overflow-x:auto;white-space:pre-wrap}\
@media print{body{margin:0;max-width:none;font-size:11pt}h2,h3{break-after:avoid}\
table,pre,li{break-inside:avoid}}";

/// The dossier as one printable HTML page: inline styles, no scripts, no
/// external files.
pub fn render_html(d: &Dossier) -> String {
    let mut s = String::new();
    s.push_str("<!doctype html>\n");
    let _ = writeln!(s, "<!-- {MARKER} v{FORMAT_VERSION} -->");
    let _ = writeln!(
        s,
        "<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"generator\" content=\"StockWise {}\">\n\
         <meta name=\"robots\" content=\"noindex\">\n\
         <title>Family continuity dossier</title>\n<style>{STYLE}</style>\n</head>\n<body>",
        env!("CARGO_PKG_VERSION")
    );
    s.push_str("<h1>Family continuity dossier</h1>\n");
    let _ = writeln!(
        s,
        "<p>Prepared on {} with StockWise {}. It lists where the investment accounts are, who to \
         contact, and how to restore the encrypted StockWise backup. It holds <strong>no \
         passwords, PINs, API keys, tokens or passphrases</strong>, and account numbers show \
         only their last 4 digits.</p>",
        d.prepared,
        env!("CARGO_PKG_VERSION")
    );
    if d.redact_amounts {
        s.push_str(
            "<p class=\"note\">Amounts are left out of this copy (<code>--redact-amounts</code>).</p>\n",
        );
    }

    s.push_str("<h2>Who to contact</h2>\n<table><tbody>\n");
    let h = &d.household;
    for (label, v) in [
        ("Executor or trusted person", &h.executor),
        ("Tax adviser or CA", &h.tax_adviser),
        ("Encrypted backup (.swbak) kept at", &h.backup_location),
        (
            "Backup passphrase kept at (never written here)",
            &h.passphrase_location,
        ),
    ] {
        let _ = writeln!(
            s,
            "<tr><th scope=\"row\">{label}</th><td>{}</td></tr>",
            esc(or_missing(v))
        );
    }
    s.push_str("</tbody></table>\n");

    s.push_str("<h2>Accounts</h2>\n");
    if d.accounts.is_empty() {
        s.push_str(
            "<p>No accounts recorded. Add them with <code>stockwise continuity add</code>.</p>\n",
        );
    } else {
        s.push_str(
            "<table><thead><tr><th>Account</th><th>Institution</th><th>Account id</th>\
             <th>Jurisdiction</th><th>Type</th><th>Nominee or beneficiary</th>\
             <th>StockWise data</th></tr></thead><tbody>\n",
        );
        for p in &d.accounts {
            let a = &p.account;
            let nominee = if a.nominee_or_beneficiary_registered {
                nominee_word(a).to_string()
            } else {
                format!("<span class=\"fail\">{}</span>", nominee_word(a))
            };
            let _ = writeln!(
                s,
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{nominee}</td><td>{}</td></tr>",
                esc(&a.name),
                esc(&a.institution),
                esc(a.account_masked_id.as_deref().unwrap_or("–")),
                esc(a.jurisdiction.as_deref().unwrap_or("–")),
                esc(a.wrapper_type.as_deref().unwrap_or("–")),
                esc(&holds(a)),
            );
        }
        s.push_str("</tbody></table>\n");
        for p in &d.accounts {
            let a = &p.account;
            let _ = writeln!(
                s,
                "<h3>{} ({})</h3>\n<ul>\n<li>Contact and claim notes: {}</li>\n\
                 <li>Nominee or beneficiary: {}</li>",
                esc(&a.institution),
                esc(&a.name),
                esc(or_missing(&a.contact_or_claim_notes)),
                nominee_word(a)
            );
            if let Some(u) = &a.updated {
                let _ = writeln!(s, "<li>Details last updated: {}</li>", esc(u));
            }
            if p.slices.is_empty() {
                s.push_str("<li>Holdings in StockWise: none recorded</li>\n</ul>\n");
            } else {
                let _ = writeln!(s, "<li>Holdings in StockWise: {}</li>\n</ul>", p.holdings);
                html_slices(&mut s, &p.slices, d.redact_amounts);
            }
        }
    }

    if !d.unlinked.is_empty() {
        s.push_str("<h2>Holdings not linked to an account</h2>\n");
        for u in &d.unlinked {
            let _ = writeln!(
                s,
                "<p>Portfolio <code>{}</code>: {} holding(s).</p>",
                esc(&u.portfolio),
                u.holdings
            );
            html_slices(&mut s, &u.slices, d.redact_amounts);
        }
    }

    s.push_str("<h2>Approximate allocation</h2>\n");
    if d.allocation.is_empty() {
        s.push_str("<p>No holdings recorded in StockWise.</p>\n");
    } else {
        let _ = writeln!(s, "<p class=\"note\">{}</p>", esc(&basis_note(d)));
        html_slices(&mut s, &d.allocation, d.redact_amounts);
    }

    s.push_str("<h2>Checks</h2>\n<ul>\n");
    let passed = d
        .report
        .checks
        .iter()
        .filter(|f| f.status == Status::Ok)
        .count();
    for f in &d.report.checks {
        if let Some(label) = flag_label(f.status) {
            let class = match f.status {
                Status::Fail => "fail",
                Status::Warn => "warn",
                _ => "info",
            };
            let _ = writeln!(
                s,
                "<li><span class=\"{class}\">{label}:</span> {}</li>",
                esc(&f.detail)
            );
        }
    }
    let _ = writeln!(
        s,
        "<li>{passed} check(s) passed. Run <code>stockwise continuity check</code> for the \
         current state.</li>\n</ul>"
    );

    s.push_str("<h2>Restore the StockWise data from the backup</h2>\n<ol>\n");
    for step in restore_steps(h) {
        let kept = step
            .kept
            .as_deref()
            .map_or(String::new(), |k| format!(" It is kept at: {}.", esc(k)));
        let _ = write!(
            s,
            "<li><p>{}{kept}{}</p>",
            html_inline(step.before),
            html_inline(step.after)
        );
        if let Some(cmd) = step.command {
            let _ = write!(s, "<pre><code>{}</code></pre>", esc(cmd));
        }
        s.push_str("</li>\n");
    }
    s.push_str("</ol>\n<h2>Not in this dossier</h2>\n<ul>\n");
    for line in NOT_INCLUDED {
        let _ = writeln!(s, "<li>{}</li>", html_inline(line));
    }
    let _ = writeln!(
        s,
        "</ul>\n<hr>\n<p class=\"note\">{}</p>\n</body>\n</html>",
        esc(DISCLAIMER)
    );
    s
}

/// Whether a file starts like a dossier this command wrote (the
/// [`MARKER`] in its first lines), so `export` may replace it.
pub fn is_dossier(head: &[u8]) -> bool {
    let head = &head[..head.len().min(512)];
    String::from_utf8_lossy(head).contains(MARKER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::portfolio::{Holding, Lot};

    fn day(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn change(institution: &str) -> AccountChange {
        AccountChange {
            institution: Some(institution.into()),
            ..Default::default()
        }
    }

    fn lot(qty: f64, price: f64, account: Option<&str>) -> Lot {
        let mut l = Lot::new(qty, price, "2024-01-15", "manual");
        l.account = account.map(str::to_string);
        l
    }

    fn holding(symbol: &str, lots: Vec<Lot>) -> Holding {
        let shares = lots.iter().map(|l| l.qty).sum();
        Holding {
            symbol: symbol.into(),
            shares,
            avg_cost: 0.0,
            added_at: "2024-01-15".into(),
            lots,
        }
    }

    fn portfolio(holdings: Vec<Holding>) -> Portfolio {
        Portfolio {
            holdings,
            ..Default::default()
        }
    }

    fn no_price(_: &str) -> Option<CachedPrice> {
        None
    }

    fn us_book(value_usd: f64) -> Book {
        // One share at the given price, valued at cost.
        book(
            "us",
            &portfolio(vec![holding("AAPL", vec![lot(1.0, value_usd, None)])]),
            &no_price,
        )
    }

    fn rule(r: &Report, rule: Rule) -> Vec<&Finding> {
        r.checks.iter().filter(|f| f.rule == rule).collect()
    }

    #[test]
    fn account_ids_keep_only_the_last_four_digits() {
        assert_eq!(mask_account_id("1234567890123456").unwrap(), "••••3456");
        assert_eq!(mask_account_id("IN300123-45678901").unwrap(), "••••8901");
        assert_eq!(mask_account_id(" xxxx 1234 ").unwrap(), "••••1234");
        assert_eq!(mask_account_id("12").unwrap(), "••••12");
        // Already masked: unchanged.
        assert_eq!(mask_account_id("••••3456").unwrap(), "••••3456");
        assert!(mask_account_id("joint account").is_err());
        assert!(mask_account_id("").is_err());
    }

    #[test]
    fn adding_an_account_masks_its_id_and_refuses_secrets() {
        let mut c = Continuity::default();
        let notes = c
            .add(
                "Zerodha",
                AccountChange {
                    account_id: Some("1208160012345678".into()),
                    jurisdiction: Some("in".into()),
                    nominee: Some(true),
                    portfolio: Some(Some("Default".into())),
                    lot_account: Some("Zerodha".into()),
                    ..change("Zerodha Broking")
                },
                "2026-11-30",
            )
            .unwrap();
        let a = c.account("zerodha").unwrap();
        assert_eq!(a.account_masked_id.as_deref(), Some("••••5678"));
        assert_eq!(a.jurisdiction.as_deref(), Some("IN"));
        assert_eq!(a.portfolio.as_deref(), Some("default"));
        assert_eq!(a.lot_account.as_deref(), Some("zerodha"));
        assert!(notes[0].contains("••••5678"), "{notes:?}");
        let saved = serde_json::to_string(&c).unwrap();
        assert!(!saved.contains("1208160012345678"), "{saved}");
        assert_eq!(c.version, FORMAT_VERSION);

        // A duplicate, a missing institution, a secret or a full number in
        // the notes are refused, and nothing changes.
        assert!(c.add("zerodha", change("X"), "2026-11-30").is_err());
        assert!(
            c.add("other", AccountChange::default(), "2026-11-30")
                .is_err()
        );
        let before = c.clone();
        for notes in [
            "password: hunter2",
            "PIN = 4321",
            "STOCKWISE_BACKUP_PASSPHRASE=correct-horse",
            "token sk-live-0123456789abcdefABCDEF",
            "call 1800 1234 5678 9012",
        ] {
            let err = c
                .edit(
                    "zerodha",
                    AccountChange {
                        notes: Some(notes.into()),
                        ..Default::default()
                    },
                    "2026-11-30",
                )
                .unwrap_err()
                .to_string();
            assert!(err.contains("--notes"), "{notes}: {err}");
        }
        assert_eq!(c, before);
        // A lot account needs a portfolio.
        assert!(
            c.add(
                "groww",
                AccountChange {
                    lot_account: Some("groww".into()),
                    ..change("Groww")
                },
                "2026-11-30"
            )
            .is_err()
        );
        // Ordinary contact notes are fine, phone numbers with their code too.
        c.edit(
            "zerodha",
            AccountChange {
                notes: Some(
                    "Claims: support@zerodha.com, +91 80 4718 1888. Passphrase is in the family vault."
                        .into(),
                ),
                portfolio: Some(None),
                ..Default::default()
            },
            "2026-12-01",
        )
        .unwrap();
        let a = c.account("zerodha").unwrap();
        assert!(a.portfolio.is_none() && a.lot_account.is_none());
        assert_eq!(a.updated.as_deref(), Some("2026-12-01"));
        assert!(c.remove("ZERODHA").is_ok());
        assert!(c.remove("zerodha").is_err());
    }

    #[test]
    fn secrets_are_recognised_without_flagging_ordinary_notes() {
        for secret in [
            "password: hunter2",
            "Passphrase = tr0ub4dor",
            "my api key: abc",
            "TOTP: JBSWY3DP",
            "OPENAI_API_KEY=sk-abc",
            "export STOCKWISE_TELEGRAM_TOKEN=123",
            "Bearer FAKEACCESSTOKEN9x8y7z6w5v4u3t2s1r",
            "ghp_0123456789abcdefghijklmnopqrstuv",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig",
            "-----BEGIN PRIVATE KEY-----",
        ] {
            assert!(secret_reason(secret).is_some(), "{secret}");
        }
        for fine in [
            "Password manager: 1Password, family vault",
            "Passphrase is in the safe deposit box",
            "Call the claims desk, ref CLM-2024-00012345",
            "Dropbox/Backups/stockwise-2026-01-15.swbak",
            "Rahul Sharma CA, rahul.sharma1990@example.com",
            "pinned note: ask for the transmission form",
            "PIN code 400001",
        ] {
            assert!(secret_reason(fine).is_none(), "{fine}");
        }
    }

    #[test]
    fn long_numbers_are_masked_but_dates_and_phones_stay() {
        assert_eq!(
            mask_long_numbers("card 1234 5678 9012 3456 ok"),
            "card ••••3456 ok"
        );
        assert_eq!(mask_long_numbers("DP IN30012345678901"), "DP IN••••8901");
        assert_eq!(mask_long_numbers("a/c 123456789"), "a/c ••••6789");
        for keep in [
            "+91 98765 43210",
            "+1 415-555-0123",
            "from 2026-01-15 to 2027-01-15",
            "PIN code 400001",
            "ref 12345678",
        ] {
            assert_eq!(mask_long_numbers(keep), keep);
        }
        assert!(!long_numbers("98765 43210").is_empty(), "a bare phone");
    }

    #[test]
    fn sanitized_removes_secrets_from_a_hand_edited_file() {
        let c: Continuity = serde_json::from_str(
            r#"{"version":1,"household":{"passphrase_location":"passphrase: tr0ub4dor&3"},
               "accounts":[{"name":"x","institution":"Bank token=abcdef",
               "account_masked_id":"9876543210123456","contact_or_claim_notes":"acct 9876543210123456"}]}"#,
        )
        .unwrap();
        let s = c.sanitized();
        let text = serde_json::to_string(&s).unwrap();
        assert!(!text.contains("tr0ub4dor"), "{text}");
        assert!(!text.contains("abcdef"), "{text}");
        assert!(!text.contains("9876543210123456"), "{text}");
        assert_eq!(s.accounts[0].account_masked_id.as_deref(), Some("••••3456"));
        assert_eq!(
            s.accounts[0].contact_or_claim_notes.as_deref(),
            Some("acct ••••3456")
        );
    }

    #[test]
    fn a_newer_file_is_not_changed() {
        let mut c = Continuity {
            version: FORMAT_VERSION + 1,
            ..Default::default()
        };
        assert!(c.add("x", change("X"), "2026-11-30").is_err());
        assert!(c.set_household(HouseholdChange::default()).is_err());
    }

    #[test]
    fn household_fields_are_set_cleared_and_checked() {
        let mut c = Continuity::default();
        c.set_household(HouseholdChange {
            executor: Some("Asha, +91 98200 00000".into()),
            backup_location: Some("Google Drive > Family > stockwise.swbak".into()),
            ..Default::default()
        })
        .unwrap();
        assert!(c.household.executor.is_some());
        assert!(
            c.set_household(HouseholdChange {
                passphrase_location: Some("passphrase: hunter2".into()),
                ..Default::default()
            })
            .is_err()
        );
        c.set_household(HouseholdChange {
            executor: Some(" ".into()),
            ..Default::default()
        })
        .unwrap();
        assert!(c.household.executor.is_none());
        assert!(c.household.backup_location.is_some());
    }

    #[test]
    fn nominee_flag_fails_the_check() {
        let mut c = Continuity::default();
        c.add(
            "a",
            AccountChange {
                nominee: Some(true),
                ..change("A")
            },
            "2026-11-30",
        )
        .unwrap();
        c.add("b", change("B"), "2026-11-30").unwrap();
        let r = check(&c, &[], None, true);
        let n = rule(&r, Rule::Nominee);
        assert_eq!(n.len(), 2);
        assert_eq!(n[0].status, Status::Ok);
        assert_eq!(n[1].status, Status::Fail);
        assert_eq!(n[1].subject.as_deref(), Some("b"));
        assert!(n[1].fix.as_deref().unwrap().contains("--nominee yes"));
        assert!(!r.ok);
        assert_eq!(
            nominee_flags(&c),
            ["B (b): no nominee or beneficiary registered"]
        );
        // No accounts at all is a warning, not a failure.
        let empty = check(&Continuity::default(), &[], None, true);
        assert!(empty.ok);
        assert_eq!(rule(&empty, Rule::Accounts)[0].status, Status::Warn);
    }

    #[test]
    fn us_situs_threshold_is_above_60000_not_at_it() {
        let at = check(
            &Continuity::default(),
            &[us_book(60_000.0)],
            Some(Country::India),
            true,
        );
        let f = rule(&at, Rule::UsEstateTax)[0];
        assert_eq!(f.status, Status::Ok, "{}", f.detail);
        assert!(!at.us_estate.exceeds);
        assert_eq!(at.us_estate.us_situs_usd, 60_000.0);

        let above = check(
            &Continuity::default(),
            &[us_book(60_000.01)],
            Some(Country::India),
            true,
        );
        let f = rule(&above, Rule::UsEstateTax)[0];
        assert_eq!(f.status, Status::Fail);
        assert!(above.us_estate.exceeds);
        assert_eq!(above.us_estate.applies, Some(true));
        assert!(f.detail.contains("USD 60,000"), "{}", f.detail);
        assert!(f.detail.contains("India"), "{}", f.detail);
        assert_eq!(above.us_estate.valued_at_cost, 1);

        // Residence unknown: ask, never guess.
        let unknown = check(&Continuity::default(), &[us_book(70_000.0)], None, true);
        let f = rule(&unknown, Rule::UsEstateTax)[0];
        assert_eq!(f.status, Status::Warn);
        assert!(f.fix.as_deref().unwrap().contains("--residence"));
        assert_eq!(unknown.us_estate.applies, None);
        assert!(unknown.ok);

        // A US person: not applicable.
        let us = check(
            &Continuity::default(),
            &[us_book(70_000.0)],
            Some(Country::Us),
            true,
        );
        assert_eq!(rule(&us, Rule::UsEstateTax)[0].status, Status::Info);
        assert_eq!(us.us_estate.applies, Some(false));

        // Redacted: the threshold is named, the holding's amount is not.
        let r = check(
            &Continuity::default(),
            &[us_book(72_345.0)],
            Some(Country::Uk),
            false,
        );
        let f = rule(&r, Rule::UsEstateTax)[0];
        assert!(!f.detail.contains("72,345"), "{}", f.detail);
        assert!(f.detail.contains("United Kingdom") || f.detail.contains("UK"));
    }

    #[test]
    fn us_situs_counts_bare_us_tickers_only() {
        for s in ["AAPL", "BRK-B", "VOO", "msft"] {
            assert!(is_us_situs(s), "{s}");
        }
        for s in [
            "TCS.NS",
            "MF:120503",
            "BTC-USD",
            "VUSA.L",
            "^GSPC",
            "EURUSD=X",
            "",
        ] {
            assert!(!is_us_situs(s), "{s}");
        }
    }

    #[test]
    fn cached_prices_value_positions_and_cost_is_the_fallback() {
        let p = portfolio(vec![
            holding(
                "AAPL",
                vec![lot(10.0, 150.0, Some("vested")), lot(5.0, 100.0, None)],
            ),
            holding("TCS.NS", vec![lot(2.0, 3000.0, None)]),
        ]);
        let price = |s: &str| {
            (s == "AAPL").then_some(CachedPrice {
                price: 200.0,
                as_of: day("2026-11-28"),
            })
        };
        let b = book("default", &p, &price);
        assert_eq!(b.positions.len(), 3);
        let vested = b
            .positions
            .iter()
            .find(|p| p.lot_account.as_deref() == Some("vested"))
            .unwrap();
        assert_eq!(vested.value_minor, 200_000);
        assert_eq!(vested.cost_minor, 150_000);
        assert_eq!(vested.priced_on, Some(day("2026-11-28")));
        assert!(vested.us_situs);
        let tcs = b.positions.iter().find(|p| p.symbol == "TCS.NS").unwrap();
        assert_eq!((tcs.value_minor, tcs.priced_on), (600_000, None));
        assert_eq!(tcs.currency, "INR");

        let slices = allocation(&b.positions);
        let usd: Vec<&Slice> = slices.iter().filter(|s| s.currency == "USD").collect();
        assert_eq!(usd.len(), 1);
        assert_eq!(usd[0].holdings, 1);
        assert_eq!(usd[0].value_minor, 300_000);
        assert!((usd[0].share_pct - 100.0).abs() < 1e-9);
    }

    #[test]
    fn positions_go_to_one_account_and_coverage_names_the_gaps() {
        let p = portfolio(vec![
            holding("TCS.NS", vec![lot(1.0, 3000.0, Some("zerodha"))]),
            holding("INFY.NS", vec![lot(1.0, 1500.0, Some("groww"))]),
        ]);
        let books = vec![book("default", &p, &no_price)];
        let mut c = Continuity::default();
        c.add(
            "zerodha",
            AccountChange {
                portfolio: Some(Some("default".into())),
                lot_account: Some("zerodha".into()),
                nominee: Some(true),
                ..change("Zerodha")
            },
            "2026-11-30",
        )
        .unwrap();
        c.add(
            "old",
            AccountChange {
                portfolio: Some(Some("gone".into())),
                nominee: Some(true),
                ..change("Old Bank")
            },
            "2026-11-30",
        )
        .unwrap();
        let r = check(&c, &books, Some(Country::India), true);
        let cov = rule(&r, Rule::Coverage);
        assert_eq!(cov.len(), 1);
        assert_eq!(cov[0].status, Status::Warn);
        assert!(cov[0].detail.contains("groww"), "{}", cov[0].detail);
        assert!(
            cov[0]
                .fix
                .as_deref()
                .unwrap()
                .contains("--lot-account groww")
        );
        let link = rule(&r, Rule::PortfolioLink);
        assert_eq!(link.len(), 1);
        assert!(link[0].detail.contains("gone"));
        // Warnings only: the check passes.
        assert!(r.ok, "{:?}", r.checks);
        assert!(r.problems >= 2);

        // A whole-portfolio account covers the rest.
        c.add(
            "family",
            AccountChange {
                portfolio: Some(Some("default".into())),
                nominee: Some(true),
                ..change("Groww")
            },
            "2026-11-30",
        )
        .unwrap();
        let r = check(&c, &books, Some(Country::India), true);
        assert_eq!(rule(&r, Rule::Coverage)[0].status, Status::Ok);
        let d = dossier(&c, &books, None, day("2026-11-30"), false);
        let zerodha = d
            .accounts
            .iter()
            .find(|p| p.account.name == "zerodha")
            .unwrap();
        let family = d
            .accounts
            .iter()
            .find(|p| p.account.name == "family")
            .unwrap();
        assert_eq!((zerodha.holdings, family.holdings), (1, 1));
        assert!(d.unlinked.is_empty());
    }

    fn sample() -> (Continuity, Vec<Book>) {
        let mut c = Continuity::default();
        c.add(
            "zerodha",
            AccountChange {
                account_id: Some("1208160012345678".into()),
                jurisdiction: Some("IN".into()),
                wrapper_type: Some("demat".into()),
                nominee: Some(false),
                notes: Some("Claims: support@zerodha.com | ask for the transmission form".into()),
                portfolio: Some(Some("default".into())),
                ..change("Zerodha <Broking>")
            },
            "2026-11-30",
        )
        .unwrap();
        c.add(
            "vested",
            AccountChange {
                account_id: Some("US-778899".into()),
                jurisdiction: Some("US".into()),
                wrapper_type: Some("brokerage".into()),
                nominee: Some(true),
                portfolio: Some(Some("us".into())),
                ..change("Vested")
            },
            "2026-11-30",
        )
        .unwrap();
        c.set_household(HouseholdChange {
            executor: Some("Asha Rao, +91 98200 00000".into()),
            tax_adviser: Some("R. Mehta & Co, CA".into()),
            backup_location: Some("Google Drive > Family".into()),
            passphrase_location: Some("Family 1Password vault".into()),
        })
        .unwrap();
        let books = vec![
            book(
                "default",
                &portfolio(vec![
                    holding("TCS.NS", vec![lot(10.0, 3000.0, None)]),
                    holding("MF:120503", vec![lot(100.0, 50.0, None)]),
                ]),
                &no_price,
            ),
            book(
                "us",
                &portfolio(vec![holding("AAPL", vec![lot(400.0, 180.0, None)])]),
                &no_price,
            ),
        ];
        (c, books)
    }

    #[test]
    fn markdown_dossier_lists_accounts_contacts_allocation_and_restore_steps() {
        let (c, books) = sample();
        let d = dossier(&c, &books, Some(Country::India), day("2026-11-30"), false);
        let md = render_markdown(&d);
        assert!(md.starts_with("<!-- stockwise:continuity-dossier v1 -->"));
        assert!(is_dossier(md.as_bytes()));
        for want in [
            "# Family continuity dossier",
            "Zerodha \\<Broking\\>",
            "••••5678",
            "••••8899",
            "NOT registered",
            "Asha Rao, +91 98200 00000",
            "R. Mehta & Co, CA",
            "Google Drive \\> Family",
            "Family 1Password vault",
            "support@zerodha.com \\| ask",
            "INR 30,000",
            "USD 72,000",
            "Mutual funds",
            "**Red flag:** Zerodha",
            "US-situated shares worth about USD 72,000",
            "stockwise backup restore PATH/TO/FILE.swbak --dry-run",
            "STOCKWISE_HOME",
            "--passphrase-fd N",
        ] {
            assert!(md.contains(want), "missing {want:?} in\n{md}");
        }
        assert!(!md.contains("1208160012345678"));
    }

    #[test]
    fn redacted_dossier_has_shares_but_no_amounts() {
        let (c, books) = sample();
        for redact in [true, false] {
            let d = dossier(&c, &books, Some(Country::India), day("2026-11-30"), redact);
            for text in [render_markdown(&d), render_html(&d)] {
                assert_eq!(text.contains("72,000"), !redact);
                assert_eq!(text.contains("30,000"), !redact);
                assert_eq!(text.contains("Approx. value"), !redact);
                assert!(text.contains("Share of currency"));
                assert!(text.contains("100.0%"));
            }
        }
    }

    #[test]
    fn html_dossier_is_self_contained_and_escaped() {
        let (c, books) = sample();
        let d = dossier(&c, &books, None, day("2026-11-30"), false);
        let html = render_html(&d);
        assert!(html.starts_with("<!doctype html>\n<!-- stockwise:continuity-dossier v1 -->"));
        assert!(is_dossier(html.as_bytes()));
        assert!(html.contains("Zerodha &lt;Broking&gt;"));
        assert!(!html.contains("<Broking>"));
        assert!(html.contains("@media print"));
        for external in ["<script", "<link", "src=", "@import", "url("] {
            assert!(!html.contains(external), "{external}");
        }
        assert!(html.trim_end().ends_with("</html>"));
    }

    #[test]
    fn empty_dossier_still_renders() {
        let d = dossier(&Continuity::default(), &[], None, day("2026-11-30"), false);
        let md = render_markdown(&d);
        assert!(md.contains("No accounts recorded"));
        assert!(md.contains("No holdings recorded"));
        assert!(render_html(&d).contains("No accounts recorded"));
    }

    #[test]
    fn dossier_files_are_told_apart_from_others() {
        assert!(is_dossier(b"<!-- stockwise:continuity-dossier v1 -->\n# x"));
        assert!(!is_dossier(b"# My notes\n"));
        let late = format!("{}{MARKER}", " ".repeat(600));
        assert!(!is_dossier(late.as_bytes()));
        assert_eq!(
            DossierFormat::from_path(Path::new("d.HTML")),
            DossierFormat::Html
        );
        assert_eq!(
            DossierFormat::from_path(Path::new("dossier.md")),
            DossierFormat::Md
        );
        assert_eq!(DossierFormat::from_path(Path::new("x")), DossierFormat::Md);
    }

    #[test]
    fn export_never_contains_credentials_seeded_in_the_data_directory() {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-continuity-secrets-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("portfolios")).unwrap();
        let put = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        // Fake credentials in every place StockWise or a user might keep them.
        let secrets = [
            "FAKEkiteAPIkey0001",
            "FAKEACCESSTOKEN9x8y7z6w5v4u3t2s1r",
            "JBSWY3DPEHPK3PXPFAKE",
            "123456789:FAKE-telegram-bot-token-AAAA",
            "hooks.slack.com/services/T000FAKE/B000FAKE/XXXXFAKE",
            "correct-horse-battery-FAKE",
            "sk-FAKEopenai0123456789abcdefABCDEF",
            "hunter2FAKE",
            "tr0ub4dorFAKE",
            "1234567890123456",
            "eyJhbGciOiJIUzI1NiJ9.eyJGQUtFIjoxfQ.FAKEsig0123456789",
            "9876543210987654",
        ];
        put(
            "zerodha_config.json",
            r#"{"api_key":"FAKEkiteAPIkey0001","access_token":"FAKEACCESSTOKEN9x8y7z6w5v4u3t2s1r"}"#,
        );
        put(
            "angel_config.json",
            r#"{"client_code":"FAKE01","totp_secret":"JBSWY3DPEHPK3PXPFAKE","pin":"9999"}"#,
        );
        put(
            "gtt_seen_zerodha.json",
            r#"{"token":"FAKEACCESSTOKEN9x8y7z6w5v4u3t2s1r"}"#,
        );
        put(
            "config.toml",
            "[notify]\ntelegram_token = \"123456789:FAKE-telegram-bot-token-AAAA\"\n\
             slack_webhook = \"https://hooks.slack.com/services/T000FAKE/B000FAKE/XXXXFAKE\"\n",
        );
        put(
            ".env",
            "STOCKWISE_BACKUP_PASSPHRASE=correct-horse-battery-FAKE\n\
             OPENAI_API_KEY=sk-FAKEopenai0123456789abcdefABCDEF\n",
        );
        put(
            "portfolio.json",
            r#"{"version":2,"holdings":[{"symbol":"TCS.NS","shares":10,"avg_cost":3000,
               "lots":[{"qty":10,"price":3000,"date":"2024-01-15","source":"broker:zerodha"}]}]}"#,
        );
        std::fs::write(
            dir.join("portfolios/us.json"),
            r#"{"version":2,"holdings":[{"symbol":"AAPL","shares":400,"avg_cost":180,
               "lots":[{"qty":400,"price":180,"date":"2024-01-15","source":"manual"}]}]}"#,
        )
        .unwrap();
        // A hand-edited continuity file with secrets pasted into its text.
        put(
            FILE,
            r#"{"version":1,
               "household":{"executor":"Asha, password: hunter2FAKE",
                 "tax_adviser":"CA Mehta OPENAI_API_KEY=sk-FAKEopenai0123456789abcdefABCDEF",
                 "backup_location":"Drive STOCKWISE_BACKUP_PASSPHRASE=correct-horse-battery-FAKE",
                 "passphrase_location":"passphrase: tr0ub4dorFAKE"},
               "accounts":[
                 {"name":"zerodha","institution":"Zerodha","account_masked_id":"1234567890123456",
                  "nominee_or_beneficiary_registered":false,"portfolio":"default",
                  "contact_or_claim_notes":"token: eyJhbGciOiJIUzI1NiJ9.eyJGQUtFIjoxfQ.FAKEsig0123456789"},
                 {"name":"vested","institution":"Vested FAKEACCESSTOKEN9x8y7z6w5v4u3t2s1r",
                  "nominee_or_beneficiary_registered":true,"portfolio":"us",
                  "contact_or_claim_notes":"acct 9876543210987654, totp: JBSWY3DPEHPK3PXPFAKE"}]}"#,
        );

        let c = Continuity::load_at(&dir).unwrap();
        let books: Vec<Book> = read_portfolios(&dir)
            .unwrap()
            .iter()
            .map(|(n, p)| book(n, p, &no_price))
            .collect();
        assert_eq!(books.len(), 2);
        for redact in [false, true] {
            let d = dossier(&c, &books, Some(Country::India), day("2026-11-30"), redact);
            for text in [render_markdown(&d), render_html(&d)] {
                for s in secrets {
                    assert!(!text.contains(s), "{s} leaked into the dossier:\n{text}");
                }
                assert!(text.contains("••••3456"));
                assert!(text.contains("[removed: looked like"));
            }
        }
        // The check output never carries them either.
        let report = serde_json::to_string(&check(&c, &books, None, true)).unwrap();
        for s in secrets {
            assert!(!report.contains(s), "{s} leaked into the check");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

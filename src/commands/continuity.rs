//! `stockwise continuity`: account metadata for the family (add, edit,
//! remove, list, household), the red-flag check, and the printable dossier.
//! Everything runs offline from local files; values come from prices
//! already cached on this computer, else from cost.

use super::*;
use crate::continuity::{self as cont, Continuity, DossierFormat, Status};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

/// The investor's tax residence from `[profile] residence`; never guessed.
fn residence() -> Option<crate::tax::Country> {
    crate::config::get()
        .profile
        .residence
        .as_deref()
        .and_then(crate::tax::Country::parse)
}

fn print_notes(notes: &[String]) {
    for n in notes {
        println!("  {}", n.dimmed());
    }
}

pub fn cmd_continuity_add(name: &str, change: cont::AccountChange) -> Result<()> {
    let notes = crate::store::update(cont::FILE, |c: &mut Continuity| {
        c.add(name, change, &today())
    })?;
    let name = cont::account_name(name)?;
    println!("\n  {} Recorded account {}", "✓".green(), name.cyan());
    print_notes(&notes);
    println!(
        "  {}\n",
        "`stockwise continuity check` lists what is still missing.".dimmed()
    );
    Ok(())
}

pub fn cmd_continuity_edit(name: &str, change: cont::AccountChange) -> Result<()> {
    let notes = crate::store::update(cont::FILE, |c: &mut Continuity| {
        c.edit(name, change, &today())
    })?;
    let name = cont::account_name(name)?;
    println!("\n  {} Updated account {}", "✓".green(), name.cyan());
    print_notes(&notes);
    println!();
    Ok(())
}

pub fn cmd_continuity_remove(name: &str) -> Result<()> {
    let gone = crate::store::update(cont::FILE, |c: &mut Continuity| c.remove(name))?;
    println!(
        "\n  {} Removed account {} ({})\n",
        "✓".green(),
        gone.name.cyan(),
        cont::safe_text(&gone.institution)
    );
    Ok(())
}

pub fn cmd_continuity_household(change: cont::HouseholdChange) -> Result<()> {
    let data_dir = crate::store::data_dir_location()?;
    let c = if change.is_empty() {
        Continuity::load_at(&data_dir)?
    } else {
        crate::store::update(cont::FILE, |c: &mut Continuity| {
            c.set_household(change)?;
            Ok(c.clone())
        })?
    };
    let h = c.sanitized().household;
    print_header("Family continuity — household");
    let show = |v: &Option<String>| match v {
        Some(v) => v.clone(),
        None => "not recorded".dimmed().to_string(),
    };
    print_kv("Executor or trusted person", &show(&h.executor));
    print_kv("Tax adviser or CA", &show(&h.tax_adviser));
    print_kv("Backup kept at", &show(&h.backup_location));
    print_kv("Passphrase kept at", &show(&h.passphrase_location));
    println!(
        "\n  {}\n",
        "Never the passphrase itself: write where it is kept.".dimmed()
    );
    Ok(())
}

pub fn cmd_continuity_list(json: bool) -> Result<()> {
    let c = Continuity::load_at(&crate::store::data_dir_location()?)?.sanitized();
    if json {
        return output::print_json(&c);
    }
    print_header("Family continuity — accounts");
    if c.accounts.is_empty() {
        println!(
            "  No accounts recorded. Add one:\n  {}\n",
            "stockwise continuity add zerodha --institution Zerodha --nominee yes --link-portfolio default"
                .cyan()
        );
        return Ok(());
    }
    println!(
        "  {:<16} {:<22} {:<10} {:<5} {:<12} {:<9} {}",
        "Account".bold(),
        "Institution".bold(),
        "Id".bold(),
        "Where".bold(),
        "Type".bold(),
        "Nominee".bold(),
        "Holds".bold()
    );
    for a in &c.accounts {
        let nominee = if a.nominee_or_beneficiary_registered {
            "yes".green().to_string()
        } else {
            "NO".red().bold().to_string()
        };
        let holds = match (&a.portfolio, &a.lot_account) {
            (Some(p), Some(k)) => format!("{p} ({k} lots)"),
            (Some(p), None) => p.clone(),
            _ => "–".to_string(),
        };
        println!(
            "  {:<16} {:<22} {:<10} {:<5} {:<12} {:<9} {}",
            a.name.cyan(),
            truncate(&a.institution, 22),
            a.account_masked_id.as_deref().unwrap_or("–"),
            a.jurisdiction.as_deref().unwrap_or("–"),
            truncate(a.wrapper_type.as_deref().unwrap_or("–"), 12),
            nominee,
            holds
        );
        if let Some(n) = &a.contact_or_claim_notes {
            println!("  {:<16} {}", "", n.dimmed());
        }
    }
    println!();
    Ok(())
}

/// `s` cut to `n` characters with an ellipsis.
fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// The last price cached on this computer for each symbol: a stored daily
/// close, a market snapshot or a fund NAV, whichever is newest. No request
/// leaves the machine.
fn cached_prices(symbols: &BTreeSet<String>) -> HashMap<String, cont::CachedPrice> {
    let mut out = HashMap::new();
    if symbols.is_empty() {
        return out;
    }
    let now = chrono::Utc::now().timestamp();
    let snapshots =
        crate::db::with_db(|d| d.query_snapshots(&Default::default())).unwrap_or_default();
    let date_of = |ts: i64| chrono::DateTime::from_timestamp(ts, 0).map(|t| t.date_naive());
    for sym in symbols {
        let mut best: Option<cont::CachedPrice> = None;
        let mut offer = |price: f64, as_of: Option<chrono::NaiveDate>| {
            if let Some(as_of) = as_of
                && price.is_finite()
                && price > 0.0
                && best.is_none_or(|b| as_of > b.as_of)
            {
                best = Some(cont::CachedPrice { price, as_of });
            }
        };
        if let Some(id) = crate::offmarket::fund_id(sym) {
            if let Some((d, nav)) = crate::db::with_db(|d| d.get_navs(id))
                .unwrap_or_default()
                .into_iter()
                .last()
            {
                offer(nav, chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok());
            }
        } else {
            if let Some(bar) =
                crate::db::with_db(|d| d.get_bars(sym, "1d", now - 400 * 86_400, now))
                    .unwrap_or_default()
                    .last()
            {
                offer(bar.close, date_of(bar.ts));
            }
            if let Some(s) = snapshots
                .iter()
                .find(|s| s.symbol.eq_ignore_ascii_case(sym))
                && let Some(p) = s.price
            {
                offer(p, date_of(s.updated_at));
            }
        }
        if let Some(b) = best {
            out.insert(sym.clone(), b);
        }
    }
    out
}

/// Every local portfolio as positions, valued at cached prices.
fn local_books(data_dir: &Path) -> Result<Vec<cont::Book>> {
    let portfolios = cont::read_portfolios(data_dir)?;
    let symbols: BTreeSet<String> = portfolios
        .iter()
        .flat_map(|(_, p)| p.holdings.iter().map(|h| h.symbol.clone()))
        .collect();
    let prices = cached_prices(&symbols);
    let price = |s: &str| prices.get(s).copied();
    Ok(portfolios
        .iter()
        .map(|(name, p)| cont::book(name, p, &price))
        .collect())
}

pub fn cmd_continuity_check(json: bool) -> Result<()> {
    let data_dir = crate::store::data_dir_location()?;
    let c = Continuity::load_at(&data_dir)?;
    let books = local_books(&data_dir)?;
    let report = cont::check(&c, &books, residence(), true);
    if json {
        output::print_json(&report)?;
    } else {
        print_check(&report);
    }
    let failed = report
        .checks
        .iter()
        .filter(|f| f.status == Status::Fail)
        .count();
    if failed > 0 {
        bail!("{failed} continuity red flag(s); see the report above");
    }
    Ok(())
}

fn print_check(r: &cont::Report) {
    print_header("Family continuity — check");
    for f in &r.checks {
        let mark = match f.status {
            Status::Ok => "✓".green(),
            Status::Info => "·".dimmed(),
            Status::Warn => "!".yellow(),
            Status::Fail => "✗".red(),
        };
        println!("  {} {}", mark, f.detail);
        if let Some(fix) = &f.fix {
            println!("      {}", format!("fix: {fix}").dimmed());
        }
    }
    let us = &r.us_estate;
    if !us.holdings.is_empty() {
        print_section("US-situated shares (estate tax for non-US persons)");
        for h in &us.holdings {
            let basis = h
                .priced_on
                .map_or("at cost".to_string(), |d| format!("cached {d}"));
            println!(
                "  {:<14} {:<10} {:>14}  {}",
                h.symbol.cyan(),
                h.portfolio,
                cont::amount(crate::money::to_minor(h.value_usd), "USD"),
                basis.dimmed()
            );
        }
        println!(
            "  {:<25} {:>14}  {}",
            "Total".bold(),
            cont::amount(crate::money::to_minor(us.us_situs_usd), "USD").bold(),
            format!(
                "threshold {}",
                cont::amount(crate::money::to_minor(us.threshold_usd), "USD")
            )
            .dimmed()
        );
    }
    println!(
        "\n  {} problem(s) across {} account(s).",
        r.problems, r.accounts
    );
    println!("\n  {}\n", r.disclaimer.dimmed().italic());
}

/// Write `text` to `path` owner-only (0600), replacing it atomically. An
/// existing file is replaced only when it is a dossier, or with `force`.
fn write_dossier(path: &Path, text: &str, force: bool) -> Result<()> {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.is_dir() {
            bail!("{} is a directory; name a file", path.display());
        }
        let mut head = vec![0u8; 512];
        let n = std::fs::File::open(path)
            .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
            .unwrap_or(0);
        if !force && !cont::is_dossier(&head[..n]) {
            bail!(
                "{} exists and is not a StockWise dossier; pass --force to replace it, or \
                 choose another --output",
                path.display()
            );
        }
    }
    crate::backup::write_private(path, text.as_bytes())
}

pub fn cmd_continuity_export(
    output: Option<PathBuf>,
    format: Option<DossierFormat>,
    redact_amounts: bool,
    force: bool,
) -> Result<()> {
    let format = format
        .or_else(|| output.as_deref().map(DossierFormat::from_path))
        .unwrap_or(DossierFormat::Md);
    let data_dir = crate::store::data_dir_location()?;
    let c = Continuity::load_at(&data_dir)?;
    let books = local_books(&data_dir)?;
    let d = cont::dossier(
        &c,
        &books,
        residence(),
        chrono::Local::now().date_naive(),
        redact_amounts,
    );
    let text = match format {
        DossierFormat::Md => cont::render_markdown(&d),
        DossierFormat::Html => cont::render_html(&d),
    };
    let path = output.unwrap_or_else(|| {
        PathBuf::from(format!(
            "stockwise-dossier-{}.{}",
            chrono::Local::now().format("%Y-%m-%d"),
            format.extension()
        ))
    });
    if path.as_os_str() == "-" {
        print!("{text}");
        return Ok(());
    }
    write_dossier(&path, &text, force)?;
    println!(
        "\n  {} Wrote the dossier to {} (owner-only)",
        "✓".green(),
        path.display().to_string().cyan()
    );
    println!(
        "  {} account(s), {} red flag(s). It holds no passwords, keys or tokens{}.",
        d.accounts.len(),
        d.report
            .checks
            .iter()
            .filter(|f| f.status == Status::Fail)
            .count(),
        if redact_amounts {
            " and no amounts"
        } else {
            "; it does list institutions and approximate amounts"
        }
    );
    println!(
        "  {}\n",
        "Print it, or keep it with your will, and export it again after a change.".dimmed()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "stockwise-continuity-cmd-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dossier_is_written_owner_only_and_never_over_another_file() {
        let dir = temp("write");
        let path = dir.join("dossier.md");
        write_dossier(
            &path,
            "<!-- stockwise:continuity-dossier v1 -->\n# one\n",
            false,
        )
        .unwrap();
        // An earlier dossier is replaced.
        write_dossier(
            &path,
            "<!-- stockwise:continuity-dossier v1 -->\n# two\n",
            false,
        )
        .unwrap();
        assert!(std::fs::read_to_string(&path).unwrap().contains("# two"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Any other file needs --force.
        let notes = dir.join("notes.md");
        std::fs::write(&notes, "# My notes\n").unwrap();
        let err = write_dossier(&notes, "<!-- stockwise:continuity-dossier v1 -->\n", false)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--force"), "{err}");
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), "# My notes\n");
        write_dossier(&notes, "<!-- stockwise:continuity-dossier v1 -->\n", true).unwrap();
        assert!(cont::is_dossier(&std::fs::read(&notes).unwrap()));
        // A directory is refused even with --force.
        assert!(write_dossier(&dir, "x", true).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn truncate_keeps_short_text() {
        assert_eq!(truncate("Zerodha", 22), "Zerodha");
        assert_eq!(truncate("abcdef", 4), "abc…");
    }
}

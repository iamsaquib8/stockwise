//! Score a local model on the MCP tool cases:
//! `cargo run -p stockwise-mcp --example mcp_eval -- --model <name>`
//!
//! Options: `--endpoint <url>` (default `http://127.0.0.1:11434`),
//! `--case <id>` (repeatable), `--answers` (what the model did where it failed), `--allow-remote`. Exits non-zero unless every case passes.

use anyhow::{Context, Result, bail, ensure};
use stockwise_mcp::evals::{Ollama, grade, suite};

#[tokio::main]
async fn main() -> Result<()> {
    let mut endpoint = "http://127.0.0.1:11434".to_string();
    let (mut model, mut only) = (None, Vec::new());
    let (mut allow_remote, mut answers) = (false, false);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().with_context(|| format!("{arg} needs a value"));
        match arg.as_str() {
            "--endpoint" => endpoint = value()?,
            "--model" => model = Some(value()?),
            "--case" => only.push(value()?),
            "--answers" => answers = true,
            "--allow-remote" => allow_remote = true,
            _ => bail!("unknown argument `{arg}`"),
        }
    }
    let model = model.context("pass --model <name> (see `ollama list`)")?;
    let runner = Ollama::new(&endpoint, &model, allow_remote)?;
    let suite = suite()?;
    for id in &only {
        ensure!(
            suite.cases.iter().any(|case| case.id == *id),
            "no case `{id}`"
        );
    }
    let version = runner.version().await?;

    let (mut cases, mut full, mut passed, mut total) = (0, 0, 0, 0);
    for case in &suite.cases {
        if !only.is_empty() && !only.contains(&case.id) {
            continue;
        }
        // A transport failure stops the run: scoring it would blame the model.
        let transcript = runner
            .run_case(case)
            .await
            .with_context(|| format!("case {}", case.id))?;
        let score = grade(&suite, case, &transcript);
        println!("{:<22} {}/{}", case.id, score.passed, score.total);
        for failure in &score.failures {
            println!("    {failure}");
        }
        if answers && !score.failures.is_empty() {
            for call in &transcript.calls {
                println!(
                    "    > {} {}",
                    call.tool,
                    serde_json::Value::from(call.args.clone())
                );
            }
            for line in transcript.answer.lines() {
                println!("    | {line}");
            }
        }
        cases += 1;
        full += usize::from(score.failures.is_empty());
        passed += score.passed;
        total += score.total;
    }
    println!("\n{version}: {full}/{cases} cases, {passed}/{total} checks");
    ensure!(full == cases, "{} case(s) failed", cases - full);
    Ok(())
}

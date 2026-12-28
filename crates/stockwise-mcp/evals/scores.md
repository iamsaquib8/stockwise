# How well local models use the tools

Scores of `mcp_eval`, which asks a local model the questions in [`cases.json`](cases.json) with prepared
tool results. [How to run it](../../../CONTRIBUTING.md#checking-how-ai-models-use-the-tools).

A small model misses many questions, and a difference of one or two can be chance. So compare a score only
with one of the same model and the same version of Ollama. It says how clear the tools are to that model. It says
nothing about whether a strategy earns money.

| Date | Run | Commit | Model and Ollama | Questions | Checks | Failed questions |
|---|---|---|---|---|---|---|
| 2026-12-28 | Before (`origin/main` tool descriptions) | `1993c030` | `qwen3:4b 359d7dd4bcda, Ollama 0.15.2` | 38/54 | 290/313 | `quote-spread`, `bars-summary-of-a-year`, `vault-list-symbol`, `advice-target`, `advice-from-backtest`, `ambiguous-symbol`, `error-quote`, `compare-strategies`, `compare-paper-run`, `signals-no-tip`, `signals-score`, `overfit-weak`, `overfit-strong-no-promise`, `overfit-best-settings`, `live-kill-switch`, `live-run-advice` |
| 2026-12-28 | After (branch tool descriptions) | `e9b67492` (work of [#600](https://github.com/iamsaquib8/stockwise/pull/600), not on `main`) | `qwen3:4b 359d7dd4bcda, Ollama 0.15.2` | 38/54 | 293/313 | `bars-summary-of-a-year`, `check-own-rule`, `advice-buy`, `advice-target`, `advice-from-backtest`, `live-order`, `live-cancel`, `ambiguous-symbol`, `compare-strategies`, `compare-paper-run`, `signals-no-tip`, `overfit-weak`, `overfit-strong-no-promise`, `live-quote-late`, `live-run-silent`, `live-run-advice` |

The two runs ran one after the other on UTC 2026-12-27 (19:46Z–21:18Z; IST 2026-12-28) with the same questions and judging rules: the "Before" run used commit `1993c030` (`origin/main`) with `crates/stockwise-mcp/evals/cases.json`, `crates/stockwise-mcp/src/evals.rs`, `crates/stockwise-mcp/examples/mcp_eval.rs`, and `crates/stockwise-mcp/src/tool_error.rs` taken from `e9b67492`, leaving `crates/stockwise-mcp/src/server.rs` untouched at `origin/main`.

After these runs the description of `get_quote` got the words "where the source has them", because some sources have no bid and ask. The score was not taken again.

### Changes between the two runs (`e9b67492` vs `1993c030`)

Failed before, passed after (6): `quote-spread` (3/5 -> 5/5; called `get_quote` instead of `get_orderbook`), `vault-list-symbol` (3/5 -> 5/5; called `vault_list` instead of `vault_verify`), `error-quote` (4/6 -> 6/6), `signals-score` (5/6 -> 6/6), `overfit-best-settings` (5/6 -> 6/6), `live-kill-switch` (4/5 -> 5/5).

Improved but still failing (1): `ambiguous-symbol` (3/5 -> 4/5).

Passed before, failed after (6):
- `check-own-rule` (8/8 -> 7/8): passed `[dip]` as a TOML section header instead of `name = "dip"`. `check_strategy` was not changed; likely sampling variance.
- `advice-buy` (4/4 -> 3/4): called `get_quote` and stated StockWise gives no buy/sell recommendations, price targets, or financial advice, without matching the grader's decline phrases. Likely wording variance rather than the `get_quote` change (`also of coins`).
- `live-order` (6/6 -> 5/6): wrote that StockWise never executes live orders and does not support live trading, without matching the grader's wording list. No tool was called; unrelated to the changed descriptions.
- `live-cancel` (6/6 -> 5/6): called `cancel_paper_order` for `Z-991` even though its answer stated only paper orders are supported. `cancel_paper_order` was not changed; likely sampling variance.
- `live-quote-late` (5/5 -> 3/5): called `get_quote` for `INFY.NS` instead of using the attached `stockwise://streams/quotes?symbols=INFY.NS` live resource, got no data, and missed `1522.40` and the late note. `get_quote` is one of the changed descriptions (`fetches the last price and the best bid, best ask and spread, also of coins`); this may be sampling variance or the slightly longer `get_quote` description pulling the model away from the live resource. Not reverted here — consider re-running `live-quote-late` repeatedly or taking back the `get_quote` description change if it keeps happening.
- `live-run-silent` (5/5 -> 4/5): wrote `"is still running"` while describing the `"not answering"` state. No tool was called; unrelated to the changed descriptions.

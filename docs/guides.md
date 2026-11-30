# What do you want to do?

The guides below are short walkthroughs. Each one starts from a goal, gives
commands you can copy, shows what the output looks like and ends with links to
the [commands reference](commands.md) for every option.

New to StockWise? Do the [quickstart](quickstart.md) first. It takes five
minutes.

## Pick your path

| I want to | Read | Main commands |
|---|---|---|
| See my real returns across brokers and mutual funds | [Import your trades and see true returns](guide-portfolio.md) | `import`, `portfolio`, `portfolio lots` |
| Know what the rules say about each of my holdings | [Review your holdings with rule-based actions](guide-actions.md) | `portfolio review`, `verdict` |
| See what moved today and what's hot | [See what's hot and what changed today](guide-daily.md) | `today`, `hot`, `digest`, `worker` |
| Find candidates and check how past lists did | [Find candidates with picks](guide-picks.md) | `picks --horizon short --cap small`, `picks review` |
| Estimate my capital-gains tax, check it against my broker and fill my ITR | [File your Indian capital-gains tax](guide-tax.md) | `tax in`, `harvest`, `tax advance`, `tax reconcile`, `tax export in` |
| Check a stock or fund quickly | [Check a stock or fund fast](guide-research.md) | `quote`, `deep`, `score`, `events`, `mf` |
| Put new money where I am underweight, or raise cash at the lowest tax | [Rebalance to target weights](guide-rebalance.md) | `portfolio target`, `rebalance --inflow`, `rebalance --raise` |
| See my whole net worth: deposits, PPF/EPF, 401(k)/ISA, gold, property and loans next to my portfolio | [Track your net worth](guide-networth.md) | `networth add`, `networth`, `networth --as-of` |
| Get the right cost basis for my RSUs and ESPP shares and see how much of my money is my employer | [RSUs, ESPP and employer stock](guide-equity-comp.md) | `equity-comp import`, `equity-comp`, `equity-comp grant add` |
| Ask Claude or Cursor about my portfolio | [Use StockWise from Claude, Gemini, Codex or Cursor](guide-mcp.md) | `mcp` |
| Get a message when a price or RSI level is reached | [Set up alerts and the daemon](guide-alerts.md) | `alert`, `notify`, `daemon` |
| Test an idea on past data, or practise with paper money | [Backtest and practise on past markets](guide-practice.md) | `backtest`, `sim replay` |
| Use the numbers in a script or spreadsheet | [Script it with JSON, CSV and jq](guide-scripting.md) | `--json`, `--csv` |
| Make sure my family can find every account and restore my data | [Prepare a family continuity dossier](guide-continuity.md) | `continuity add`, `continuity check`, `continuity export` |

## Where each guide fits

StockWise does four jobs. The guides follow them.

1. **What to do with my holdings.** Start with
   [Import your trades](guide-portfolio.md), then
   [Review your holdings with rule-based actions](guide-actions.md),
   [See what's hot and what changed today](guide-daily.md),
   [Rebalance](guide-rebalance.md),
   [Track your net worth](guide-networth.md) and
   [RSUs, ESPP and employer stock](guide-equity-comp.md).
2. **Indian capital-gains tax.** Read [File your Indian capital-gains
   tax](guide-tax.md). It needs the portfolio from job 1.
3. **Find candidates and look things up.**
   [Find candidates with picks](guide-picks.md),
   [Check a stock or fund fast](guide-research.md) and
   [Set up alerts](guide-alerts.md).
4. **AI access with local data.** [Use StockWise from Claude or
   Cursor](guide-mcp.md). [Script it](guide-scripting.md) covers the same data
   for your own tools.

[Backtest and practise](guide-practice.md) sits beside these. It uses past
prices and paper money, never your portfolio.
[Prepare a family continuity dossier](guide-continuity.md) is for the day
someone else needs to find your accounts and restore your data.

## Not here?

- Every command and option is in the [commands reference](commands.md). The
  [cheatsheet](cheatsheet.md) lists the common ones on one page.
- Errors and empty results are covered in [Troubleshooting](troubleshooting.md).
- Live orders through a broker are in [Brokers](brokers.md). They move real
  money, so they have no guide here.

StockWise is for education and information. Its actions are rule-based
educational signals, not financial advice; StockWise is not a SEBI-registered
investment adviser or research analyst. See the [disclaimer](disclaimer.md).

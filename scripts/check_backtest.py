#!/usr/bin/env python3
"""Work out a small backtest without StockWise, to check the engine against.

    python3 scripts/check_backtest.py crates/stockwise-engine/tests/data/hand_prices.csv \
        crates/stockwise-engine/tests/data/hand_expected.json

The rules, written from docs/backtesting.md and docs/methodology.md, not from the Rust code:
buy 20% of the account when the 10-day average crosses above the 30-day one, sell it all on the cross
back, fill at the next open with 0.05% slippage, and pay the charges of an Indian delivery trade.
Keep this file free of StockWise code: its worth is that it can disagree.
"""

import csv
import json
import sys
from decimal import ROUND_HALF_UP, Decimal as D, getcontext

getcontext().prec = 40
START = D(100000)
FAST, SLOW = 10, 30


def charges(side, price, qty):
    traded = price * qty
    brokerage = min(D(20), traded * D("0.001"))
    exchange = traded * D("0.0000297")
    sebi = traded * D("0.000001")
    gst = (brokerage + exchange + sebi) * D("0.18")
    stt = traded * D("0.001")
    last = traded * D("0.00015") if side == "buy" else D("15.93")
    total = brokerage + exchange + sebi + gst + stt + last
    return total.quantize(D("0.01"), ROUND_HALF_UP)


def replay(bars):
    cash, held, waiting, was_above = START, D(0), None, None
    closes, fills, values = [], [], []
    for bar in bars:
        day, opened, close = bar["day"], D(bar["open"]), D(bar["close"])
        if waiting:
            side, qty = waiting
            waiting = None
            price = opened * (D("1.0005") if side == "buy" else D("0.9995"))
            fee = charges(side, price, qty)
            sign = 1 if side == "buy" else -1
            cash -= sign * price * qty + fee
            held += sign * qty
            fills.append({"day": int(day), "side": side, "qty": qty, "price": price, "fee": fee})
        closes.append(close)
        value = cash + held * close
        values.append(value)
        if len(closes) < SLOW:
            continue
        above = sum(closes[-FAST:]) / FAST > sum(closes[-SLOW:]) / SLOW
        if was_above is False and above and held == 0:
            # 5% of the cash is kept back for a gap up and for charges.
            qty = min(value * D("0.2"), cash * D("0.95")) // close
            waiting = ("buy", qty) if qty > 0 else None
        elif was_above and not above and held > 0:
            waiting = ("sell", held)
        was_above = above
    return fills, values


def summary(fills, values):
    returns = [float(b / a - 1) for a, b in zip([START, *values], values)]
    mean = sum(returns) / len(returns)
    spread = (sum((r - mean) ** 2 for r in returns) / (len(returns) - 1)) ** 0.5
    peak, fall = START, D(0)
    for value in values:
        peak = max(peak, value)
        fall = max(fall, (peak - value) / peak * 100)
    return {
        "fills": [{k: v if k in ("day", "side") else format(v.normalize(), "f") for k, v in f.items()} for f in fills],
        "total_fees": format(sum(f["fee"] for f in fills).normalize(), "f"),
        "final_equity": format(values[-1].normalize(), "f"),
        "max_drawdown_pct": float(fall),
        "sharpe": mean / spread * 252**0.5,
    }


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    with open(sys.argv[1], newline="") as prices:
        result = summary(*replay(list(csv.DictReader(prices))))
    with open(sys.argv[2], "w") as out:
        json.dump(result, out, indent=2)
        out.write("\n")
    print(f"{len(result['fills'])} fills, final value {result['final_equity']}")

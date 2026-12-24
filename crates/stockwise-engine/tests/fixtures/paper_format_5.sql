PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE cash (
    currency TEXT PRIMARY KEY,
    amount   TEXT NOT NULL
);
INSERT INTO cash VALUES('USD:2','98733.00');
INSERT INTO cash VALUES('GBP:2','87330.00');
CREATE TABLE orders (
    client_order_id TEXT PRIMARY KEY,
    venue_order_id  TEXT NOT NULL,
    instrument      TEXT NOT NULL,
    side            TEXT NOT NULL,
    qty             TEXT NOT NULL,
    order_type      TEXT NOT NULL,
    tif             TEXT NOT NULL,
    status          TEXT NOT NULL,
    ts_ns           INTEGER NOT NULL
, currency TEXT, cost_model TEXT, eligible_ns INTEGER, first_day INTEGER, limits_checked INTEGER, closes_only INTEGER);
INSERT INTO orders VALUES('cli-1','paper-1','AUTO:AAPL','BUY','5','"Market"','"Day"','filled',1798020593536220000,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO orders VALUES('cli-2','paper-2','AUTO:VOD.L','BUY','100','"Market"','"Day"','filled',1798020594595434000,NULL,NULL,NULL,NULL,NULL,NULL);
INSERT INTO orders VALUES('cli-3','paper-3','AUTO:VOD.L','BUY','10','{"Limit":{"price":"120"}}','"Gtc"','open',1798020595954207000,'GBP:2','{"name":"none","brokerage":{"flat":null,"percent":null},"stt_buy_pct":"0","stt_sell_pct":"0","exchange_pct":"0","sebi_pct":"0","stamp_buy_pct":"0","gst_pct":"0","dp_per_sell":"0","slippage_bps":"0"}',1798020595954207000,NULL,1,0);
CREATE TABLE fills (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    client_order_id TEXT NOT NULL,
    venue_order_id  TEXT NOT NULL,
    instrument      TEXT NOT NULL,
    side            TEXT NOT NULL,
    fill_price      TEXT NOT NULL,
    fill_qty        TEXT NOT NULL,
    fee_amount      TEXT NOT NULL,
    fee_currency    TEXT NOT NULL,
    ts_ns           INTEGER NOT NULL
, booked_ns INTEGER);
INSERT INTO fills VALUES(1,'cli-1','paper-1','AUTO:AAPL','BUY','253.40','5','0.00','USD:2',1798020593536220000,1798020593536220000);
INSERT INTO fills VALUES(2,'cli-2','paper-2','AUTO:VOD.L','BUY','126.7','100','0.00','GBP:2',1798020594595434000,1798020594595434000);
CREATE TABLE trading_day (
    id  INTEGER PRIMARY KEY CHECK (id = 1),
    day INTEGER NOT NULL
);
INSERT INTO trading_day VALUES(1,20810);
CREATE TABLE day_start (
    day         INTEGER NOT NULL,
    instrument  TEXT NOT NULL,
    price       TEXT,
    known       INTEGER NOT NULL,
    first_price TEXT,
    PRIMARY KEY (day, instrument)
);
CREATE TABLE clock_doubts (
    day    INTEGER PRIMARY KEY,
    direct INTEGER NOT NULL
);
CREATE TABLE last_prices (
    instrument TEXT PRIMARY KEY,
    price      TEXT NOT NULL,
    day        INTEGER NOT NULL,
    ts_ns      INTEGER NOT NULL
);
INSERT INTO last_prices VALUES('AUTO:AAPL','253.40',20810,1798020570000000000);
INSERT INTO last_prices VALUES('AUTO:VOD.L','126.7',20810,1798020570000000000);
COMMIT;
PRAGMA user_version = 5;

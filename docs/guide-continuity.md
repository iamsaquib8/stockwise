# Prepare a family continuity dossier

This guide records where each of your investment accounts is held, checks that
each one has a nominee or beneficiary, and prints a one-file dossier your
spouse, family or executor can use to find every account and restore your
encrypted StockWise backup. The dossier holds **no passwords, PINs, API keys,
tokens or passphrases**, and account numbers show only their last 4 digits.

Everything runs offline from local files. StockWise does not file claims or
contact institutions, and nothing here is legal, tax or estate advice.

You need: a portfolio (see [Import your trades](guide-portfolio.md)) and,
ideally, an encrypted backup (see [Backups](commands.md#backups)).

## 1. Record each account

Give each account a short name, its institution, and whether a nominee or
beneficiary is registered. Link it to the StockWise portfolio it holds.

```bash
stockwise continuity add zerodha --institution "Zerodha" --account-id 1208160012345678 --jurisdiction IN --wrapper demat --nominee yes --link-portfolio default --lot-account zerodha
stockwise continuity add groww --institution "Groww" --jurisdiction IN --wrapper demat --nominee no --link-portfolio default --lot-account groww
stockwise continuity add vested --institution "Vested (DriveWealth)" --jurisdiction US --wrapper brokerage --nominee no --link-portfolio us
```

```text
  ✓ Recorded account zerodha
  Account id stored as ••••5678: only the last 4 digits are kept.
  `stockwise continuity check` lists what is still missing.
```

- `--account-id` keeps only the last 4 digits. The full number never reaches
  the file.
- `--nominee` is `no` until you say `yes`, so an account you are unsure about
  shows up as a red flag.
- `--lot-account` is for a portfolio that spans brokers: lots imported from
  Zerodha are saved under `zerodha`, from Groww under `groww`, and
  `import --account NAME` names one yourself (`stockwise portfolio lots TCS`
  shows each lot's account). Leave it out when the account holds the whole
  portfolio.
- `--notes` is for how to reach the institution or start a claim. Text that
  looks like a password, PIN, key or token is refused, and so is a long
  account or card number. Write phone numbers with their country code.

```bash
stockwise continuity edit vested --notes "Claims: support desk, +1 415 555 0123; ask for the estate transfer pack"
stockwise continuity list
```

## 2. Name the people and places

```bash
stockwise continuity household --executor "Asha Rao (spouse), +91 98200 00000" --tax-adviser "R. Mehta & Co, CA, +91 22 4000 0000"
stockwise continuity household --backup-location "Google Drive > Family > StockWise" --passphrase-location "Family 1Password vault, item StockWise backup"
```

Write where the passphrase is kept, never the passphrase itself: a value like
`passphrase: ...` is refused.

## 3. Check for red flags

```bash
stockwise continuity check
```

```text
  ✓ Zerodha (zerodha): nominee or beneficiary registered
  ✗ Groww (groww): no nominee or beneficiary registered. Without one, the family usually needs a succession certificate, probate or a court order to claim.
      fix: register one with Groww, then `stockwise continuity edit groww --nominee yes`
  ✓ Portfolio `default`: every holding is linked to an account
  ✓ Portfolio `us`: every holding is linked to an account
  ✗ US-situated shares worth about USD 72,000 (valued at the last cached prices) are above the USD 60,000 US estate-tax threshold for non-US persons (IRC 2101-2108; residence: India). ...
```

The check flags:

- accounts with **no nominee or beneficiary** registered;
- holdings that **no account covers**, with the `add` command that covers them;
- **US estate-tax exposure**: if you are not a US person, US-situated shares
  (US-listed stocks and ETFs such as `AAPL` or `VOO`, wherever the account is)
  above USD 60,000 can be taxed by the US when you die. The check reads your
  tax residence from `stockwise profile set --residence in` (or `us`, `uk`);
  when it is not set and the threshold is crossed, it asks you to set it
  rather than guess.

Values use the last prices cached on this computer, or cost; nothing is
fetched. A red flag makes the command exit 1, so a script can watch for it
(`stockwise continuity check --json`). `stockwise portfolio checkup` lists the
same nominee red flags.

## 4. Export the dossier

```bash
stockwise continuity export --output dossier.html
stockwise continuity export --output dossier.md --redact-amounts
```

The dossier lists who to contact, each account with its institution, masked
id, jurisdiction, type and nominee status, the approximate allocation of each
account by asset class, the red flags, and step-by-step instructions for
`backup restore` on a new computer. The HTML version is one page
with inline styles: open it in a browser and print it. `--redact-amounts`
keeps the shares of each currency and leaves out every amount, for a copy you
hand to someone who should not see them.

The file is written owner-only. Export again after any change; StockWise
replaces an earlier dossier but never another file unless you add `--force`.

## 5. Keep it current

- Keep the printed dossier with your will or important papers, and tell your
  executor where it is.
- Run `stockwise backup export` after big changes, and make sure the backup
  file sits where the dossier says.
- `continuity.json` is part of every backup, so a restore brings the account
  list back too.

See the [commands reference](commands.md#family-continuity) for every flag and
the JSON shape.

StockWise is for education and information. Nominee, beneficiary and estate-tax
rules differ by country; confirm them with each institution and a qualified
adviser. See the [disclaimer](disclaimer.md).

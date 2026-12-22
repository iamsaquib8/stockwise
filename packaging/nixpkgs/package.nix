{
  lib,
  rustPlatform,
  fetchFromGitHub,
  versionCheckHook,
  nix-update-script,
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "stockwise";
  version = "0.8.2";

  src = fetchFromGitHub {
    owner = "iamsaquib8";
    repo = "stockwise";
    tag = "v${finalAttrs.version}";
    hash = "sha256-8Q6Ld1i2hRLqusbnH/IMTLFh7T6tjUE56z9CxmN3I9k=";
  };

  cargoHash = "sha256-DfwR7hDBSMwSHJ2ZG53TMwF15PRznM/JQifdZQ5hXzk=";

  nativeInstallCheckInputs = [ versionCheckHook ];
  doInstallCheck = true;

  checkFlags = [
    # Static test fixture in the tagged source drifts relative to runtime date
    "--skip=providers::alphavantage::tests::short_history_is_refused_so_yahoo_serves_it"
    # Creates the data directory in the read-only sandbox home in v0.8.2
    # (fixed on main: reading saved data no longer creates it)
    "--skip=tools::tests::monitor_status_runs_offline_on_fixtures"
    # Looks up tickers on Yahoo; the build sandbox has no network
    "--skip=init_imports_a_groww_file_and_prints_holdings"
  ];

  passthru.updateScript = nix-update-script { };

  meta = {
    description = "Trading engine with live quotes, backtests, paper trading and MCP server";
    homepage = "https://github.com/iamsaquib8/stockwise";
    changelog = "https://github.com/iamsaquib8/stockwise/blob/v${finalAttrs.version}/CHANGELOG.md";
    license = lib.licenses.mit;
    maintainers = with lib.maintainers; [ ];
    mainProgram = "stockwise";
  };
})

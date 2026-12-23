#!/usr/bin/env node
// Runs the binary from the platform package that npm installed next to this one.
"use strict";

const { spawn } = require("child_process");
const os = require("os");
const path = require("path");

const DOCS = "https://github.com/iamsaquib8/stockwise/blob/main/docs/install.md";
const platform = `${process.platform}-${process.arch}`;
const name = `@stockwise/${platform}`;

// stderr only: stdout belongs to the binary (`stockwise mcp` speaks JSON-RPC on it).
function fail(message) {
  console.error(`stockwise: ${message}\nOther ways to install: ${DOCS}`);
  process.exit(1);
}

if (!(name in require("../package.json").optionalDependencies)) {
  fail(`there is no npm build for ${platform}.`);
}
let binary;
try {
  const root = path.dirname(require.resolve(`${name}/package.json`));
  binary = path.join(root, "bin", process.platform === "win32" ? "stockwise.exe" : "stockwise");
} catch {
  fail(
    `the package ${name} is not installed. Reinstall without --omit=optional or --no-optional. ` +
      "Linux builds need glibc, so musl systems such as Alpine are not supported.",
  );
}

const child = spawn(binary, process.argv.slice(2), { stdio: "inherit" });
const signals = ["SIGINT", "SIGTERM", "SIGHUP"];
for (const signal of signals) {
  process.on(signal, () => {
    // A Windows console sends Ctrl+C to the child too, and kill() there would end it at once.
    if (process.platform !== "win32" || signal !== "SIGINT") child.kill(signal);
  });
}
child.on("error", (error) => fail(`cannot run ${binary}: ${error.message}`));
child.on("exit", (code, signal) => {
  if (!signal) process.exit(code);
  // End the same way the binary did, so the caller sees the signal.
  for (const s of signals) process.removeAllListeners(s);
  process.exitCode = 128 + (os.constants.signals[signal] || 0);
  process.kill(process.pid, signal);
});

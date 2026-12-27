#: Template for Formula/stockwise.rb in iamsaquib8/homebrew-tap. packaging/render.sh
#: fills the @PLACEHOLDERS@ from a release's .sha256 files and drops these #: lines;
#: the `homebrew` job in .github/workflows/release.yml pushes the result on each release tag.
class Stockwise < Formula
  desc "Trading engine with live quotes, backtests, paper trading and MCP server"
  homepage "https://github.com/iamsaquib8/stockwise"
  version "@VERSION@"
  license "MIT"

  on_macos do
    on_arm do
      url "https://github.com/iamsaquib8/stockwise/releases/download/v@VERSION@/stockwise-aarch64-apple-darwin.tar.gz"
      sha256 "@SHA256_AARCH64_APPLE_DARWIN@"
    end
    on_intel do
      url "https://github.com/iamsaquib8/stockwise/releases/download/v@VERSION@/stockwise-x86_64-apple-darwin.tar.gz"
      sha256 "@SHA256_X86_64_APPLE_DARWIN@"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/iamsaquib8/stockwise/releases/download/v@VERSION@/stockwise-aarch64-unknown-linux-gnu.tar.gz"
      sha256 "@SHA256_AARCH64_UNKNOWN_LINUX_GNU@"
    end
    on_intel do
      url "https://github.com/iamsaquib8/stockwise/releases/download/v@VERSION@/stockwise-x86_64-unknown-linux-gnu.tar.gz"
      sha256 "@SHA256_X86_64_UNKNOWN_LINUX_GNU@"
    end
  end

  def install
    bin.install "stockwise"
    prefix.install "THIRD-PARTY-LICENSES.txt"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/stockwise --version")
  end
end

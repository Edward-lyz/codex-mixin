class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.2"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.2/codex-mixin-cli-1.0.2-aarch64-apple-darwin.tar.gz"
      sha256 "4874ab908071903902d49e092237fdb1dad2aea726ec3e5c43c9a0ab703bf107"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.2/codex-mixin-cli-1.0.2-x86_64-apple-darwin.tar.gz"
      sha256 "5b6d647300f3a8c3b4ef8a7bd2b5b406fd62e0a3e883da1f27a8ee1e53e590d4"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.2/codex-mixin-cli-1.0.2-aarch64-unknown-linux-musl.tar.gz"
      sha256 "d3712f5082a1c17cf1d6164749f8424fae86d248e4a1e96f9d957a90795f7284"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.2/codex-mixin-cli-1.0.2-x86_64-unknown-linux-musl.tar.gz"
      sha256 "6d142140e46903344533b2a4869ffebe07d651cf8c884073c8c531a2545b28b2"
    end
  end

  def install
    bin.install "codex-mixin"
  end

  service do
    run [opt_bin/"codex-mixin", "service", "start", "--foreground"]
    keep_alive true
    log_path var/"log/codex-mixin.log"
    error_log_path var/"log/codex-mixin.log"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/codex-mixin --version")
  end
end

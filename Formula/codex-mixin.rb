class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.6"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.6/codex-mixin-cli-1.0.6-aarch64-apple-darwin.tar.gz"
      sha256 "f17daa14fb6d7edefc3dcb9ac969cffad96cdfd5897902d76689959b945e690d"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.6/codex-mixin-cli-1.0.6-x86_64-apple-darwin.tar.gz"
      sha256 "9a1713ae46c906b44431337d73304e8d116f73a0ba81b827775db710ab457f72"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.6/codex-mixin-cli-1.0.6-aarch64-unknown-linux-musl.tar.gz"
      sha256 "e91549fb98df14d71b4fcc292117806c0a7b4b441c76b4256eb1c4c3595125ac"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.6/codex-mixin-cli-1.0.6-x86_64-unknown-linux-musl.tar.gz"
      sha256 "aff77e76b895d5f33e9081995ebc1dd5eddc4e7d790d80a610cdf1c56caecbe1"
    end
  end

  def install
    bin.install "codex-mixin"
    pkgshare.install "skills" if File.directory?("skills")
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

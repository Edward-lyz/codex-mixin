class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.1.2"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.2/codex-mixin-cli-1.1.2-aarch64-apple-darwin.tar.gz"
      sha256 "a289642e7d7974cda4d9cfc630fb04a0666a86473143ca43f38d17c0544027c7"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.2/codex-mixin-cli-1.1.2-x86_64-apple-darwin.tar.gz"
      sha256 "7a60c50e09e8f67efc8a8f0896d236116fc4f5eb1a3759fa56ea44f12e43f84d"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.2/codex-mixin-cli-1.1.2-aarch64-unknown-linux-musl.tar.gz"
      sha256 "489a1ac04558b6a8c28e85ac2689167c6a52fab4f42fae83c75a6d0455b57ef9"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.2/codex-mixin-cli-1.1.2-x86_64-unknown-linux-musl.tar.gz"
      sha256 "70e00825c5d8c4052885c096b53e5b2d335a5ee3b8b2453fe9f0149d38d16fd8"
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

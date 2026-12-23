class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.10"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.10/codex-mixin-cli-1.0.10-aarch64-apple-darwin.tar.gz"
      sha256 "0146b6f10caaca2ff8d1ef5310ae9e3a3b388f91cfce02ad157cd1ca5a3b7a15"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.10/codex-mixin-cli-1.0.10-x86_64-apple-darwin.tar.gz"
      sha256 "2d91497f0d084b8d864d172e4ede96144861be1a3f8c900863da9db145382be2"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.10/codex-mixin-cli-1.0.10-aarch64-unknown-linux-musl.tar.gz"
      sha256 "82c2108497d0afc2d2a8a99703073004a47fd75a17e87482c6ce2f40a6dbb6a6"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.10/codex-mixin-cli-1.0.10-x86_64-unknown-linux-musl.tar.gz"
      sha256 "61d5b357ed95e9b60c1a7a1985dff5e9a7de607469f456577c089bb04f1a05d6"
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

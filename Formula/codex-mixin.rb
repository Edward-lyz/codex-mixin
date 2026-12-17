class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.7"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.7/codex-mixin-cli-1.0.7-aarch64-apple-darwin.tar.gz"
      sha256 "62ca5f369e029093dc325b127550e6b8b723cfe15f1af8d71c339c2a207668eb"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.7/codex-mixin-cli-1.0.7-x86_64-apple-darwin.tar.gz"
      sha256 "7b03e3ead7d37402469dd2ec26236cf82a46d6155762a8744bab821df1db6829"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.7/codex-mixin-cli-1.0.7-aarch64-unknown-linux-musl.tar.gz"
      sha256 "24cb2d54016811cf35e13c28c6ec373c8bbbed23f0912442799fec693f811b4f"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.7/codex-mixin-cli-1.0.7-x86_64-unknown-linux-musl.tar.gz"
      sha256 "3d291d5cedadaf5781545305890c3a0f4bac4375ff93cabf28dfde1e6f9360ef"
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

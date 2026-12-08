class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.3"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.3/codex-mixin-cli-1.0.3-aarch64-apple-darwin.tar.gz"
      sha256 "afeb08d04112b3ddf357a285484a9d9aa588388d759a5c6345bef1f5a903aad7"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.3/codex-mixin-cli-1.0.3-x86_64-apple-darwin.tar.gz"
      sha256 "2ade3d8a291956d0a9eef0f3d2d848ce8a520171b2733f574e2a0205e7d12c94"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.3/codex-mixin-cli-1.0.3-aarch64-unknown-linux-musl.tar.gz"
      sha256 "af6182efc3e76317c9221fc5adcd18d674f0b73625ad1bbf7847f44a6016f8b1"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.3/codex-mixin-cli-1.0.3-x86_64-unknown-linux-musl.tar.gz"
      sha256 "49957aa3c48881675240b526bbf169739375eea55203c8ebc2c49efbbfab0165"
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

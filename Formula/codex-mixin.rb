class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.1.0"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.0/codex-mixin-cli-1.1.0-aarch64-apple-darwin.tar.gz"
      sha256 "ac8320e00c65c4fc6e46fa755cf8181414edf67554a6483211a27f9e142b6279"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.0/codex-mixin-cli-1.1.0-x86_64-apple-darwin.tar.gz"
      sha256 "1dcde4ef5f976bd4befaa518d01a617f50493e95a68aeb9109a38f9cd8d9369b"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.0/codex-mixin-cli-1.1.0-aarch64-unknown-linux-musl.tar.gz"
      sha256 "042d643888489fc17a3873da1005e6e2e151825121cb20c990cde3e65ffd703d"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.0/codex-mixin-cli-1.1.0-x86_64-unknown-linux-musl.tar.gz"
      sha256 "d13aefe35b0c04e645625f7cfb7016d73a77e4b97ce605642e6bdee2fc64eb26"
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

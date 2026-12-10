class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.4"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.4/codex-mixin-cli-1.0.4-aarch64-apple-darwin.tar.gz"
      sha256 "991d2b00fccb524a459294d6af464dee16c46aa09b500eee2012047f460f7cc0"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.4/codex-mixin-cli-1.0.4-x86_64-apple-darwin.tar.gz"
      sha256 "91e7dc657b6be224f1aab538217f9e21cfd4c73f96138684ba1fcdc88d89739d"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.4/codex-mixin-cli-1.0.4-aarch64-unknown-linux-musl.tar.gz"
      sha256 "835054ca39e2914c35c6016e890e2f8d76b93b2ff17cb8ebe0f3aee7411314b7"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.4/codex-mixin-cli-1.0.4-x86_64-unknown-linux-musl.tar.gz"
      sha256 "ba217466d75978e1bea740f56c894928d9d3528c93d94299a216bf07a7c33fcf"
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

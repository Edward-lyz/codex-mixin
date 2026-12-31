class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.1.1"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.1/codex-mixin-cli-1.1.1-aarch64-apple-darwin.tar.gz"
      sha256 "8fdb4ac3e9466285c188f1c0b9439cfb3b4e8e06c35345c6fe7a0268b9a4fc4a"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.1/codex-mixin-cli-1.1.1-x86_64-apple-darwin.tar.gz"
      sha256 "8875d19c3fc216208423fd3cbb9bf94b01d476e13bb41346193ee55b98be40a9"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.1/codex-mixin-cli-1.1.1-aarch64-unknown-linux-musl.tar.gz"
      sha256 "ec0d3e885f62a51d309394b6daded662bec83e2662907871f08bc87836abccd6"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.1/codex-mixin-cli-1.1.1-x86_64-unknown-linux-musl.tar.gz"
      sha256 "8ae524c1e45dabd77f8ef2e21a398406222039b132ecc02b4378b58fa649c656"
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

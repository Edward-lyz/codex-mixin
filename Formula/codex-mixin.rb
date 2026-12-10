class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.5"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-cli-1.0.5-aarch64-apple-darwin.tar.gz"
      sha256 "8fe451823d9fbc7e35eeab6e954dd3f9ade50a61f33e045fd5967a423030ec05"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-cli-1.0.5-x86_64-apple-darwin.tar.gz"
      sha256 "f5802394518eaf40b288c0bab58501c7d46495310f46104239f3faa7693e6397"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-cli-1.0.5-aarch64-unknown-linux-musl.tar.gz"
      sha256 "8783887bcccc7fbc55c287956a2199d537ed3c9f06eae2edfecb7ab57d011537"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-cli-1.0.5-x86_64-unknown-linux-musl.tar.gz"
      sha256 "531f8106f10c6416b31af8c8ae5d74901a68142cce8088ca03fd98c67afadce6"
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

class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.9"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.9/codex-mixin-cli-1.0.9-aarch64-apple-darwin.tar.gz"
      sha256 "8e9b72e88d5065e4ed6e86967767a0523e9c8cf0b06e1040215ff3d2675b31f3"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.9/codex-mixin-cli-1.0.9-x86_64-apple-darwin.tar.gz"
      sha256 "e2b5a1a6257b618f0c6bcf06b74a2504fd10e7e3eb96f0a48c8fb7cca2ec4d4e"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.9/codex-mixin-cli-1.0.9-aarch64-unknown-linux-musl.tar.gz"
      sha256 "557f1181a4a96b553670dd10f806f5e612db5354601a3e29e493d9c63f59c589"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.9/codex-mixin-cli-1.0.9-x86_64-unknown-linux-musl.tar.gz"
      sha256 "d6502164d39eb40fdc6cf4cff8d981f69d8360181c5aed96c878d8107ffdcc14"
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

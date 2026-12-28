class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.12"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.12/codex-mixin-cli-1.0.12-aarch64-apple-darwin.tar.gz"
      sha256 "d394f35b32ffc6b6fa40458ea94e7d21038a02982f0661ee7e644dcbb559ca4c"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.12/codex-mixin-cli-1.0.12-x86_64-apple-darwin.tar.gz"
      sha256 "91f417f1c6643e7c34ca43c9f4bcaaf1d3f6cfcf46a52184fef1f9187eda5491"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.12/codex-mixin-cli-1.0.12-aarch64-unknown-linux-musl.tar.gz"
      sha256 "f6be10a12c31e1139cce4942437dd23864f33339346645a81b7fe345c3ce1941"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.12/codex-mixin-cli-1.0.12-x86_64-unknown-linux-musl.tar.gz"
      sha256 "3898db2ef8dce85a2fd13ad945bdce313c55a31154ef8d2892a847f240955244"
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

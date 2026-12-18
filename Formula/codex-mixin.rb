class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.8"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.8/codex-mixin-cli-1.0.8-aarch64-apple-darwin.tar.gz"
      sha256 "44b191d1cdba616fd7f3c2399c627bf086d0af2103d329cc80980775edd21c71"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.8/codex-mixin-cli-1.0.8-x86_64-apple-darwin.tar.gz"
      sha256 "0a3441f9c5da6fe8f0f908330c35636037686aefb526f6e66d87a4470aa7aa78"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.8/codex-mixin-cli-1.0.8-aarch64-unknown-linux-musl.tar.gz"
      sha256 "4cd3c3c17909d0dbed9f2d6e7e2ca1584d4b69caccb69daa17137abdb8dcc6c5"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.8/codex-mixin-cli-1.0.8-x86_64-unknown-linux-musl.tar.gz"
      sha256 "29a56a752b7242143fd5fd73f674c3597d3e73b5f45a85c44cf0a18edb2bc7ab"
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

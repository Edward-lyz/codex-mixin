class CodexMixin < Formula
  desc "Local gateway that lets Codex, Claude Code and other agents use any model"
  homepage "https://github.com/Edward-lyz/codex-mixin"
  version "1.0.11"
  license "CC-BY-NC-4.0"

  on_macos do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.11/codex-mixin-cli-1.0.11-aarch64-apple-darwin.tar.gz"
      sha256 "602df58d51b09440922ab33bcdd4ddccf3c903a545dea45acba3ede5c518dd5d"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.11/codex-mixin-cli-1.0.11-x86_64-apple-darwin.tar.gz"
      sha256 "dee6c43775edad8a7bd33cde8a9e1a1c516dade55bf5eb42c506eb953ceef812"
    end
  end

  on_linux do
    on_arm do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.11/codex-mixin-cli-1.0.11-aarch64-unknown-linux-musl.tar.gz"
      sha256 "fe2c16bc88e677cca02623cd10cf199b66a4149d647b94cb6c24dba854aa891a"
    end
    on_intel do
      url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.11/codex-mixin-cli-1.0.11-x86_64-unknown-linux-musl.tar.gz"
      sha256 "c395a57b33f599329b110b5065108b6966a151504d26db697860c90d5b076ef0"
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

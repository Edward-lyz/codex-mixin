cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.9"
  sha256 arm:   "d08f384786accd2cae2435d7a09259cc3967fbafbccbd42470c105599edc82d1",
         intel: "8a9a3b9e7ec964691ee922a27159344160e1b4d4a92a72b0e7d60a9330a132c3"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.9/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

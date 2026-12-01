cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.3"
  sha256 arm:   "db4dccd713cbbbacb5674d15d6aa46521213646025268ab8dba0384e20a44f72",
         intel: "4ba2edf153e21d7e066c51b5c8380d60afe4699802d1b68f075e47828377257a"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.3/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.1.2"
  sha256 arm:   "1c5c5109281af90396c9cf2eaa606d4efa1cdae7eec8b26b38456899873f541b",
         intel: "033e31101f0d95d11c130d7f22c0e1725330d4c407734e49d38f58d633c64a8e"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.2/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

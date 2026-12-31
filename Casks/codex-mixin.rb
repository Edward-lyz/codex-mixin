cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.1.1"
  sha256 arm:   "90d13c43321d9d82130f591884d4c0c992baf6c6bb0984842e088e5a6af3f3a4",
         intel: "fdf96a43bad0fd93c2f375ed8da331f7d7e31c0a049d1b0b34ff052bc11929ad"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.1/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

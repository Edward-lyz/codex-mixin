cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.5"
  sha256 arm:   "c7e8e78a9b8dcfcb5b9c9a11054122d791bfc1f95df821a755131c3e5b7bbf66",
         intel: "7047dbdd0eeee9553427ba9bea864a7db746ca688834e9877750a457501a82ac"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.5/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

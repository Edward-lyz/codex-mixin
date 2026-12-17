cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.7"
  sha256 arm:   "6cd35d28fd85045170c34d6cfdc6f8e7088cb832000c0557e8cd06267127e0d7",
         intel: "d127c99cb1cefc39d7700a9bfb20b6905493ad5237230a2bf32f901160421631"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.7/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

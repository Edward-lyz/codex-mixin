cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.1.0"
  sha256 arm:   "fdd7a4e5783281668d6b7a667cd853b42c092da99f48a09acb3bdd7f13ce50a9",
         intel: "970d8528960ab62ad5250330311f822bffc7dbdea951ef4bea53be521c5413ba"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.1.0/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

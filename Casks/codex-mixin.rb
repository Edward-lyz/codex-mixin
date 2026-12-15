cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.6"
  sha256 arm:   "ab84abb3566298dad374d1c32741313b52f94ea00438f6a7f6601e7de08f7714",
         intel: "143178008a954d03de6af1172e13889bb92fef1571ab3df5b19ef7541a8cf3c0"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.6/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

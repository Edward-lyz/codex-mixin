cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.11"
  sha256 arm:   "4efcb2dcd4ad973f68cf0b39c8afb14677806ca8ec5170a1e6e27bbed150a9cf",
         intel: "27e846f120019c3eb02231ddd8645b8c237ede9f67775863bd3f30a541085db8"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.11/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

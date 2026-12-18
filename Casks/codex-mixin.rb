cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.8"
  sha256 arm:   "cbc7872327a97fc4a2e32218718c50566997d9528bcaf41f61026c68f39e5169",
         intel: "9c2f9b29e3a47e1cf5226581b938791917fe219c683293947cabffab72912711"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.8/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

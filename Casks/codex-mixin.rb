cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.10"
  sha256 arm:   "efaae952a68a5c46196f2d940191e3ec106911d0ca6c76d92702021eb381b376",
         intel: "b1d92e5f383fdfd067278c2807a46c3f2e5c5022fd540073e8886659b31d365d"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.10/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

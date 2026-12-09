cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.4"
  sha256 arm:   "581ca1dd321719c7c2f9030dff31adae0d275a5542cfb20470b1e00c8a6c12d2",
         intel: "bf70307e48bdb3f05d052a445a3ebaa188472dcd760d98787d1de95ec8c3d9d3"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.4/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

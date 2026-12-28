cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.12"
  sha256 arm:   "52c3cc0cbc020a08c8a6ae94a20a2dffa05a3e71a255431952eeb9534dece04c",
         intel: "82f943dde0321da719f4693c082b80053f9a1fd7a9793b1497404ad4f048e48b"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.12/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

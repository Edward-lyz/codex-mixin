cask "codex-mixin" do
  arch arm: "aarch64", intel: "x86_64"

  version "1.0.2"
  sha256 arm:   "3c1b9e15489f11447a1eab6d342adfe1925262c1f9ee8f941585420eae986053",
         intel: "6f8489945cf41f4cc4fc99b91c28b006239ffa5cfba1ce36b5d22663c7e6521c"

  url "https://github.com/Edward-lyz/codex-mixin/releases/download/v1.0.2/codex-mixin-#{version}-#{arch}-apple-darwin.dmg"
  name "Codex Mixin"
  desc "Menu bar app for the Codex Mixin model gateway"
  homepage "https://github.com/Edward-lyz/codex-mixin"

  auto_updates true
  depends_on macos: :ventura

  app "Codex Mixin.app"

  zap trash: "~/.codex-mixin"
end

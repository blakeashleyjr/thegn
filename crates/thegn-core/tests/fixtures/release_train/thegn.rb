# Fixture: the formula shape packaging/release.py renders for a release.
class Thegn < Formula
  desc "Terminal workspace manager"
  homepage "https://github.com/blakeashleyjr/thegn"
  version "0.1.0-alpha.157"
  license any_of: ["MIT", "Apache-2.0"]

  depends_on :macos
  depends_on arch: :arm64

  on_macos do
    on_arm do
      url "https://github.com/blakeashleyjr/thegn/releases/download/v0.1.0-alpha.157/thegn-v0.1.0-alpha.157-aarch64-apple-darwin.tar.gz"
      sha256 "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
    end
  end

  def install
    bin.install "thegn"
    bin.install "thegn-musl"
    bin.install_symlink "thegn" => "tg"
  end
end

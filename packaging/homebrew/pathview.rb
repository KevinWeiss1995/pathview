# Homebrew formula for pathview.
#
# This is meant to live in a Homebrew *tap* (a repo named `homebrew-tap`, in a
# `Formula/` directory), which enables:
#
#     brew tap KevinWeiss1995/tap
#     brew install pathview
#     # or, in one shot:
#     brew install KevinWeiss1995/tap/pathview
#
# To publish a new version: push a `vX.Y.Z` git tag, then update `url` and
# `sha256` below (get the checksum with `make dist` or:
#   curl -sL https://github.com/KevinWeiss1995/pathview/archive/refs/tags/vX.Y.Z.tar.gz | shasum -a 256
# ).
class Pathview < Formula
  desc "Modern, fast, beautiful traceroute replacement"
  homepage "https://github.com/KevinWeiss1995/pathview"
  url "https://github.com/KevinWeiss1995/pathview/archive/refs/tags/v0.1.0.tar.gz"
  sha256 "0000000000000000000000000000000000000000000000000000000000000000"
  license any_of: ["MIT", "Apache-2.0"]
  head "https://github.com/KevinWeiss1995/pathview.git", branch: "main"

  depends_on "rust" => :build

  def install
    system "cargo", "install", *std_cargo_args
    man1.install "docs/pathview.1"
  end

  test do
    # `brew test` runs unprivileged, and a real trace needs CAP_NET_RAW on
    # Linux — so exercise only paths that short-circuit in clap before any
    # socket is opened. Both --version and --help exit 0 without privileges.
    assert_match "pathview #{version}", shell_output("#{bin}/pathview --version")
    assert_match "traceroute", shell_output("#{bin}/pathview --help")
  end
end

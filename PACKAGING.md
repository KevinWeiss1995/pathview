# Packaging & distribution

This is the guide to getting `brew install pathview`, `dnf install pathview`, and
`apt install pathview` working.

## The one thing to understand first

Those three commands resolve package **names against repositories**, not against
your machine. So the bare one-liner works only when pathview is either:

1. **Accepted into the official repository** — homebrew-core, Fedora, or
   Debian/Ubuntu. Each is a review process with quality/notability bars and takes
   weeks-to-months. (Covered at the bottom.)
2. **Served from a repository the user enables once** — a Homebrew *tap*, a Fedora
   *COPR*, or an apt *PPA*/repo. **One enable command, then your exact
   `install pathview` line works.** This is the fast path, and everything in this
   repo is built for it.

Both paths use the packaging in this repo (`Cargo.toml` metadata, `Makefile`,
`packaging/`, `debian/`, and the release workflow). All of it has been built and
verified to produce correct `.deb` / `.rpm` / formula artifacts.

> **GitHub owner:** all URLs use `KevinWeiss1995`. Commit and push the repo
> (Cargo.lock is committed, as it should be for a binary):
>
> ```bash
> git add -A && git commit -m "pathview 0.1.0"
> gh repo create pathview --public --source=. --push
> ```
>
> The commands below use `KevinWeiss1995`; swap it if you publish under a
> different account or org.

---

## 🍺 Homebrew → `brew install pathview`

**Fast path (a tap — works today):**

1. Create a tap repo named **`homebrew-tap`** under your account and put the
   formula in it:

   ```bash
   gh repo create homebrew-tap --public --clone
   mkdir -p homebrew-tap/Formula
   cp packaging/homebrew/pathview.rb homebrew-tap/Formula/
   ```

2. Cut a release of the main repo so the formula has a tarball to point at:

   ```bash
   git tag v0.1.0 && git push origin v0.1.0
   ```

3. Fill in the formula's `sha256` (the checksum of the GitHub source tarball —
   the release workflow also prints this in its job summary):

   ```bash
   curl -sL https://github.com/KevinWeiss1995/pathview/archive/refs/tags/v0.1.0.tar.gz \
     | shasum -a 256
   ```

   Put that value in `homebrew-tap/Formula/pathview.rb`, then commit & push the tap.

4. Now anyone can run **exactly**:

   ```bash
   brew tap KevinWeiss1995/tap        # one-time
   brew install pathview        # <- your command
   ```

   (`brew install KevinWeiss1995/tap/pathview` also works without the separate tap step.)

**Bare `brew install pathview` with no tap** requires acceptance into
**homebrew-core**, which needs notability (roughly 75+ stars / 30+ forks /
30+ watchers), a stable tagged release, and `brew audit --new pathview` passing.
Submit a PR to `Homebrew/homebrew-core` when you clear that bar.

---

## 🎩 Fedora / RHEL → `dnf install pathview`

**Fast path (COPR — works today).** COPR is Fedora's free build+repo service.

1. Build a source RPM and submit it (or point COPR at your Git repo):

   ```bash
   # from a Fedora box or container:
   dnf install -y copr-cli rpkg rpm-build
   spectool -g -R packaging/rpm/pathview.spec          # fetch Source0
   rpmbuild -bs packaging/rpm/pathview.spec            # build the .src.rpm

   copr-cli create pathview --chroot fedora-rawhide-x86_64 --enable-net on
   copr-cli build pathview ~/rpmbuild/SRPMS/pathview-0.1.0-1*.src.rpm
   ```

   `--enable-net on` matters: the spec builds with cargo, which fetches crates.

2. Users then run **exactly**:

   ```bash
   sudo dnf copr enable KevinWeiss1995/pathview   # one-time
   sudo dnf install pathview                # <- your command
   ```

**Alternative (self-hosted rpm repo):** build the binary `.rpm` with
`make rpm` (or the release workflow), run `createrepo_c` over a directory of
rpms, host it, and ship a `/etc/yum.repos.d/pathview.repo`. Then
`sudo dnf install pathview` works after adding that file.

**Bare `dnf install pathview` from official Fedora** requires a package review
(Bugzilla, a sponsor) and an **offline** build with vendored crates — regenerate
the spec with `rust2rpm pathview` when you go that route.

---

## 🐧 Debian / Ubuntu → `apt install pathview`

Launchpad PPA builders and Debian's buildds are **network-isolated**, so the
simplest reliable route is a **self-hosted apt repo of a prebuilt `.deb`** (built
by `cargo deb` / the release workflow):

1. Build the `.deb` (CI does this for amd64 + arm64):

   ```bash
   make deb   # -> target/debian/pathview_0.1.0-1_<arch>.deb
   ```

2. Publish it with `aptly` or `reprepro`, e.g. with aptly:

   ```bash
   aptly repo create -distribution=stable -component=main pathview
   aptly repo add pathview target/debian/*.deb
   aptly publish repo pathview            # serve the resulting ~/.aptly/public
   ```

3. Users add the repo once, then run **exactly**:

   ```bash
   echo "deb [trusted=yes] https://apt.YOURDOMAIN/ stable main" \
     | sudo tee /etc/apt/sources.list.d/pathview.list
   sudo apt update
   sudo apt install pathview               # <- your command
   ```

   (For a signed repo, publish with a GPG key and drop the `[trusted=yes]`.)

**PPA route (Ubuntu):** the `debian/` directory here builds a source package
(`debuild -S -sa`, then `dput ppa:KevinWeiss1995/pathview ...`). Because PPA builds are
offline, you must **vendor** first:

```bash
cargo vendor vendor/                       # commit or ship this
mkdir -p .cargo && cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"
[source.vendored-sources]
directory = "vendor"
EOF
```

Then users run `sudo add-apt-repository ppa:KevinWeiss1995/pathview && sudo apt install pathview`.

**Bare `apt install pathview` from official Debian/Ubuntu** requires an ITP bug,
a sponsor, and `dh-cargo` with every dependency packaged in Debian — the longest
of the three official routes.

---

## Cutting a release (feeds all three channels)

```bash
# bump version in Cargo.toml (and debian/changelog, the spec, the man page date)
git tag vX.Y.Z && git push origin vX.Y.Z
```

`.github/workflows/release.yml` then builds `.deb` + `.rpm` (amd64 & arm64),
macOS binary tarballs, a `SHA256SUMS`, and a GitHub Release — and prints the
Homebrew `url`/`sha256` in the job summary so you can update the tap.

## Build packages locally

```bash
make build     # release binary
make deb        # .deb  (needs cargo-deb:          cargo install cargo-deb)
make rpm        # .rpm  (needs cargo-generate-rpm:  cargo install cargo-generate-rpm)
make dist       # versioned source tarball in dist/
sudo make install PREFIX=/usr/local   # or install straight to a prefix
```

## No packages yet? Install now, regardless of platform

```bash
cargo install --git https://github.com/KevinWeiss1995/pathview   # from source
# or grab a prebuilt binary tarball from the GitHub Releases page
```

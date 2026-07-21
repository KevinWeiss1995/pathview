# pathview — build & install
#
# Common flow:
#   make               # build the release binary
#   sudo make install  # install to /usr/local (override with PREFIX=)
#   make dist          # create a versioned source tarball in dist/
#   make deb / make rpm# build native packages (needs cargo-deb / cargo-generate-rpm)

CARGO   ?= cargo
PREFIX  ?= /usr/local
DESTDIR ?=

NAME     := pathview
VERSION  := $(shell grep -m1 '^version' Cargo.toml | sed -E 's/.*"([^"]+)".*/\1/')
BIN      := target/release/$(NAME)

BINDIR := $(DESTDIR)$(PREFIX)/bin
MANDIR := $(DESTDIR)$(PREFIX)/share/man/man1
DOCDIR := $(DESTDIR)$(PREFIX)/share/doc/$(NAME)
LICDIR := $(DESTDIR)$(PREFIX)/share/licenses/$(NAME)

.PHONY: all build test clean install uninstall dist deb rpm

all: build

build:
	$(CARGO) build --release --locked

test:
	$(CARGO) test --locked

$(BIN): build

install: $(BIN)
	install -d $(BINDIR) $(MANDIR) $(DOCDIR) $(LICDIR)
	install -m 0755 $(BIN) $(BINDIR)/$(NAME)
	install -m 0644 docs/$(NAME).1 $(MANDIR)/$(NAME).1
	install -m 0644 README.md $(DOCDIR)/README.md
	install -m 0644 LICENSE-MIT $(LICDIR)/LICENSE-MIT
	install -m 0644 LICENSE-APACHE $(LICDIR)/LICENSE-APACHE
	@echo "Installed $(NAME) $(VERSION) to $(PREFIX)"

uninstall:
	rm -f $(BINDIR)/$(NAME) $(MANDIR)/$(NAME).1
	rm -rf $(DOCDIR) $(LICDIR)

# Reproducible source tarball for packagers (RPM Source0, PPA orig.tar.gz, etc.)
dist:
	@mkdir -p dist
	@if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then \
		git archive --format=tar.gz --prefix=$(NAME)-$(VERSION)/ -o dist/$(NAME)-$(VERSION).tar.gz HEAD; \
	else \
		tar --exclude-vcs --exclude=target --exclude=dist \
		    -czf dist/$(NAME)-$(VERSION).tar.gz --transform 's,^,$(NAME)-$(VERSION)/,' * ; \
	fi
	@echo "Wrote dist/$(NAME)-$(VERSION).tar.gz"

deb:
	$(CARGO) deb
	@echo "Built .deb under target/debian/"

rpm: build
	$(CARGO) generate-rpm
	@echo "Built .rpm under target/generate-rpm/"

clean:
	$(CARGO) clean
	rm -rf dist

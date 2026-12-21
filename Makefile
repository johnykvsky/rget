# rget: build, test, install. Run `make` to see the targets.
#
# Packagers: DESTDIR is honoured, e.g. make install DESTDIR=pkg PREFIX=/usr

CARGO   ?= cargo
# Your home folder by default: no sudo needed. System-wide: PREFIX=/usr/local (with sudo).
PREFIX  ?= $(HOME)/.local
DESTDIR ?=
BINDIR  := $(DESTDIR)$(PREFIX)/bin
APPDIR  := $(DESTDIR)$(PREFIX)/share/applications
ICONDIR := $(DESTDIR)$(PREFIX)/share/icons/hicolor/scalable/apps
# systemd looks for your own user units in ~/.local/share, for system-wide ones in lib.
ifeq ($(PREFIX),$(HOME)/.local)
UNITDIR := $(DESTDIR)$(PREFIX)/share/systemd/user
else
UNITDIR := $(DESTDIR)$(PREFIX)/lib/systemd/user
endif
BASHDIR := $(DESTDIR)$(PREFIX)/share/bash-completion/completions
ZSHDIR  := $(DESTDIR)$(PREFIX)/share/zsh/site-functions
FISHDIR := $(DESTDIR)$(PREFIX)/share/fish/vendor_completions.d
XDG_CONFIG_HOME ?= $(HOME)/.config
AUTOSTART := $(XDG_CONFIG_HOME)/autostart/rget.desktop

BIN     := target/release/rget

# Under sudo, HOME is root's: the default PREFIX would install into /root/.local.
define not_root_home
	@if [ "$$(id -u)" = 0 ] && [ "$(origin PREFIX)" = file ]; then \
		echo "as root, give PREFIX: sudo make $@ PREFIX=/usr/local (or run make $@ without sudo)"; exit 1; fi
endef

.PHONY: help packages build release debug test check lint fmt run install uninstall clean distclean

# `make` alone only lists the targets.
.DEFAULT_GOAL := help

help:
	@echo "rget $$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
	@echo
	@echo "Build and run:"
	@echo "  make build          release build → $(BIN)"
	@echo "  make run            build and open the app (make run ARGS=\"ls\" for a CLI command)"
	@echo "  make debug          debug build (faster to compile, slower to run)"
	@echo
	@echo "Develop:"
	@echo "  make test           all tests"
	@echo "  make lint           formatting check + clippy (warnings are errors)"
	@echo "  make check          lint + test"
	@echo "  make fmt            format the code"
	@echo "  make packages       list newer versions of the packages we use (changes nothing)"
	@echo
	@echo "Install:"
	@echo "  make install        build and install for you, in $(PREFIX) (no sudo needed)"
	@echo "  make uninstall      remove it again, and the start-at-login entry (your data is kept)"
	@echo "                      system-wide: make build && sudo make install PREFIX=/usr/local"
	@echo
	@echo "Clean up:"
	@echo "  make clean          remove build artifacts"
	@echo "  make distclean      also remove stray *.part / *.part.rget files"
	@echo
	@echo "Packagers: DESTDIR is honoured, e.g. make install DESTDIR=pkg PREFIX=/usr"

# Only reports (the script works for any Cargo project); to update, run `cargo update` (compatible versions) or edit Cargo.toml.
packages:
	@CARGO="$(CARGO)" scripts/packages.sh .

# Cargo itself skips the work when nothing changed.
build release:
	$(CARGO) build --release --locked

debug:
	$(CARGO) build

test:
	$(CARGO) test --locked

# Everything CI should run: formatting, lints, tests.
check: lint test

lint:
	$(CARGO) fmt --all --check
	$(CARGO) clippy --all-targets --locked -- -D warnings

fmt:
	$(CARGO) fmt --all

# Builds and opens the app. Pass a command with ARGS:
#   make run ARGS="ls"    make run ARGS="get https://example.com/file.iso"
run:
	$(CARGO) run --release --locked -- $(ARGS)

# The icon cache is refreshed only for system-wide installs: a cache in your home folder
# would hide icons that other apps install there later.
# Builds first, except under sudo: building as root would leave root-owned files in target/.
install:
	$(not_root_home)
	@if [ "$$(id -u)" != 0 ]; then $(MAKE) --no-print-directory build; \
	elif [ ! -x $(BIN) ]; then echo "$(BIN) not found: run 'make build' first, without sudo"; exit 1; fi
	install -Dm755 $(BIN) $(BINDIR)/rget
	install -d $(APPDIR) $(UNITDIR) $(BASHDIR) $(ZSHDIR) $(FISHDIR)
	sed 's|@BIN@|$(PREFIX)/bin/rget|' data/rget.desktop > $(APPDIR)/rget.desktop
	sed 's|@BIN@|$(PREFIX)/bin/rget|' data/rget.service > $(UNITDIR)/rget.service
	chmod 644 $(APPDIR)/rget.desktop $(UNITDIR)/rget.service
	install -Dm644 data/rget.svg $(ICONDIR)/rget.svg
	$(BIN) completions bash > $(BASHDIR)/rget
	$(BIN) completions zsh > $(ZSHDIR)/_rget
	$(BIN) completions fish > $(FISHDIR)/rget.fish
	@if [ -z "$(DESTDIR)" ]; then \
		update-desktop-database -q $(PREFIX)/share/applications 2>/dev/null || true; \
		if [ "$(PREFIX)" != "$(HOME)/.local" ]; then \
			gtk-update-icon-cache -q -t -f $(PREFIX)/share/icons/hicolor 2>/dev/null || true; \
		fi; \
	fi
	@echo "installed rget $$($(BIN) --version | cut -d' ' -f2) to $(PREFIX)"
	@case ":$$PATH:" in *":$(PREFIX)/bin:"*) ;; *) echo "note: $(PREFIX)/bin is not in your PATH; add it to use rget in a terminal";; esac

# Removes what install put in PREFIX and the start-at-login entry. Your download list,
# settings and downloaded files are kept (~/.local/share/rget).
uninstall:
	$(not_root_home)
	-@[ -n "$(DESTDIR)" ] || $(BINDIR)/rget shutdown >/dev/null 2>&1 || true
	-@[ -n "$(DESTDIR)" ] || [ "$$(id -u)" = 0 ] || systemctl --user disable rget.service >/dev/null 2>&1 || true
	rm -f $(BINDIR)/rget $(APPDIR)/rget.desktop $(ICONDIR)/rget.svg $(UNITDIR)/rget.service \
		$(BASHDIR)/rget $(ZSHDIR)/_rget $(FISHDIR)/rget.fish
	@if [ -z "$(DESTDIR)" ]; then \
		rm -f "$(AUTOSTART)"; \
		update-desktop-database -q $(PREFIX)/share/applications 2>/dev/null || true; \
	fi
	@echo "removed rget from $(PREFIX) (your download list and settings are kept)"

clean:
	$(CARGO) clean

# Also removes stray test/download leftovers in the source tree.
distclean: clean
	find . \( -name '*.part' -o -name '*.part.rget' -o -name '*.part.rget.tmp' \) -type f -print -delete
	rm -rf dist coverage

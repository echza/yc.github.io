PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
DATADIR ?= $(PREFIX)/share
# polkit reads actions from /usr/share only on most distributions.
POLKITDIR ?= /usr/share/polkit-1/actions
UNITDIR ?= $(if $(filter /usr,$(PREFIX)),/usr/lib,/etc)/systemd/system
ID = io.github.echza.Sectora

all:
	cargo build --release --locked

check:
	cargo test --locked -p sectora-core

# Needs root and loop devices; writes only to temporary images.
integration: all
	BIN=$(CURDIR)/target/release/sectora tests/integration.sh

install:
	install -Dm755 target/release/sectora $(DESTDIR)$(BINDIR)/sectora
	install -Dm755 target/release/sectora-gui $(DESTDIR)$(BINDIR)/sectora-gui
	install -Dm644 data/$(ID).desktop $(DESTDIR)$(DATADIR)/applications/$(ID).desktop
	install -Dm644 data/$(ID).svg $(DESTDIR)$(DATADIR)/icons/hicolor/scalable/apps/$(ID).svg
	install -d $(DESTDIR)$(POLKITDIR) $(DESTDIR)$(UNITDIR)
	sed 's|@BINDIR@|$(BINDIR)|' data/$(ID).policy.in > $(DESTDIR)$(POLKITDIR)/$(ID).policy
	sed 's|@BINDIR@|$(BINDIR)|' data/sectora-guard.service.in > $(DESTDIR)$(UNITDIR)/sectora-guard.service

uninstall:
	rm -f $(DESTDIR)$(BINDIR)/sectora $(DESTDIR)$(BINDIR)/sectora-gui $(DESTDIR)$(DATADIR)/applications/$(ID).desktop \
	  $(DESTDIR)$(DATADIR)/icons/hicolor/scalable/apps/$(ID).svg $(DESTDIR)$(POLKITDIR)/$(ID).policy $(DESTDIR)$(UNITDIR)/sectora-guard.service

.PHONY: all check integration install uninstall

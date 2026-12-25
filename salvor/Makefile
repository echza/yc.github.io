PREFIX ?= /usr/local
DEST = $(DESTDIR)$(PREFIX)
ID = io.github.echza.Salvor

all:
	cargo build --release

check:
	cargo test

# Real filesystems, deletes and formats; needs root. See tests/e2e.py.
e2e: all
	python3 tests/e2e.py

install:
	install -Dm755 target/release/salvor $(DEST)/bin/salvor
	install -Dm755 target/release/salvor-cli $(DEST)/bin/salvor-cli
	install -Dm644 data/$(ID).desktop $(DEST)/share/applications/$(ID).desktop
	install -Dm644 data/$(ID).svg $(DEST)/share/icons/hicolor/scalable/apps/$(ID).svg
	install -Dm644 data/$(ID).metainfo.xml $(DEST)/share/metainfo/$(ID).metainfo.xml

# Package for Debian, Ubuntu and relatives.
deb: all
	data/make-deb.sh

uninstall:
	rm -f $(DEST)/bin/salvor $(DEST)/bin/salvor-cli $(DEST)/share/applications/$(ID).desktop
	rm -f $(DEST)/share/metainfo/$(ID).metainfo.xml
	rm -f $(DEST)/share/icons/hicolor/scalable/apps/$(ID).svg

.PHONY: all check e2e deb install uninstall

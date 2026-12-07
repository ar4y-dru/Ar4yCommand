CARGO ?= cargo
CARGO_TARGET_DIR ?= target
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin
DATADIR ?= $(PREFIX)/share
RELEASE_BIN ?= $(CARGO_TARGET_DIR)/release/ar4ycommander

APP_ID := com.ar4y.Ar4yCommander
export CARGO CARGO_TARGET_DIR DESTDIR BINDIR DATADIR RELEASE_BIN

.PHONY: build install uninstall
build:
	"$$CARGO" build --release --locked

# Build as a regular user first. This target only copies the finished files.
install:
	install -Dm755 -- "$$RELEASE_BIN" "$$DESTDIR$$BINDIR/ar4ycommander"
	install -Dm644 -- data/$(APP_ID).desktop "$$DESTDIR$$DATADIR/applications/$(APP_ID).desktop"
	install -Dm644 -- data/$(APP_ID)-128.png "$$DESTDIR$$DATADIR/icons/hicolor/128x128/apps/$(APP_ID).png"
	install -Dm644 -- data/$(APP_ID).metainfo.xml "$$DESTDIR$$DATADIR/metainfo/$(APP_ID).metainfo.xml"

uninstall:
	rm -f -- "$$DESTDIR$$BINDIR/ar4ycommander" \
	  "$$DESTDIR$$DATADIR/applications/$(APP_ID).desktop" \
	  "$$DESTDIR$$DATADIR/icons/hicolor/128x128/apps/$(APP_ID).png" \
	  "$$DESTDIR$$DATADIR/metainfo/$(APP_ID).metainfo.xml"

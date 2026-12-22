window-ring: src/main.rs Cargo.toml
	cargo build --release --offline
	cp target/release/window-ring window-ring.tmp
	mv -f window-ring.tmp window-ring

clean:
	rm -f window-ring window-ring.tmp
	rm -rf target

.PHONY: clean

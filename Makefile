CARGO ?= cargo
PROGRAMS = mk-virtio mk-blkd mk-fsd mk-rngd mk-sndd mk-gpud mk-viewer
PREFIX ?= /usr/local
BINDIR ?= $(PREFIX)/bin

# Cargo knows what is up to date
all:
	$(CARGO) build --release
	install -t . $(addprefix target/release/,$(PROGRAMS))

# Builds nothing, as root often has no cargo
install:
	install -d $(DESTDIR)$(BINDIR)
	install -t $(DESTDIR)$(BINDIR) $(PROGRAMS)

test:
	$(CARGO) test

# Ten million queues full of nonsense, other ones each time
fuzz:
	MKVIRTIO_RUNS=10000000 MKVIRTIO_SEED=$$(date +%s%N) \
		$(CARGO) test --release -p mkvirtio --test hostile_driver -- --nocapture

clean:
	$(CARGO) clean
	rm -f $(PROGRAMS)

.PHONY: all install test fuzz clean

# Run make -f packaging/arch.mk arch as an unprivileged user on Arch Linux.
include packaging/package.mk
.PHONY: arch check-arch
out := $(CARGO_TARGET_DIR)/arch
MUSL_COPYRIGHT ?= /usr/share/licenses/musl/COPYRIGHT

arch:
	test "$$(uname -m)" = x86_64
	(( EUID != 0 )) || { echo "Run makepkg as a regular user." >&2; exit 1; }
	command -v makepkg >/dev/null || { echo "Install the Arch build tools listed in docs/ARCH.md." >&2; exit 1; }
	$(stage)
	bash packaging/arch/build.sh --staged "$$root" "$(version)-$(revision)" "$(out)"

# The release check also compares the installed files with the Debian package.
check-arch:
	$(MAKE) -f packaging/debian.mk deb
	install -d "$(out)"
	docker run --rm --network none --cpus 2 --memory 1g --pids-limit 128 \
		--mount "type=bind,source=$(CURDIR),target=/src,readonly" \
		--mount "type=bind,source=$(abspath $(CARGO_TARGET_DIR)/debian),target=/debs,readonly" \
		--mount "type=bind,source=$(abspath $(out)),target=/artifacts" \
		-w /src \
		archlinux:base-devel@sha256:77c25013573c376b92eb96021aa0e2920d7430c0cb81c44dcfe98838d4b05b4a \
		bash packaging/arch/ci.sh "/debs/$(deb_name)" /artifacts

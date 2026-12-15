# Run from the repository root on the Debian build host with Docker available.
include packaging/debian.mk

.PHONY: check-arch
check-arch: deb
	install -d "$(CARGO_TARGET_DIR)/arch"
	docker run --rm --network none --cpus 2 --memory 1g --pids-limit 128 \
		--mount "type=bind,source=$(CURDIR),target=/src,readonly" \
		--mount "type=bind,source=$(abspath $(out)),target=/debs,readonly" \
		--mount "type=bind,source=$(abspath $(CARGO_TARGET_DIR)/arch),target=/artifacts" \
		-e SOURCE_DATE_EPOCH -w /src \
		archlinux:base-devel@sha256:77c25013573c376b92eb96021aa0e2920d7430c0cb81c44dcfe98838d4b05b4a \
		bash packaging/arch/ci.sh "/debs/$(name)" /artifacts

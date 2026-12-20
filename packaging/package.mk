# Both package formats ship the same static programs, service units, manual and notices.
SHELL := /bin/bash
.SHELLFLAGS := -euo pipefail -c
.ONESHELL:
package := airgap-backup-and-recovery
target := x86_64-unknown-linux-musl
export CARGO_TARGET_DIR ?= $(CURDIR)/target
export CC_x86_64_unknown_linux_musl ?= musl-gcc
export SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct 2>/dev/null || stat -c %Y engine/Cargo.toml)
# Avoid embedding the maintainer's home or checkout in release diagnostics.
remap := --remap-path-prefix=$(CURDIR)=/src/airgap --remap-path-prefix=$(shell rustc --print sysroot)=/rust --remap-path-prefix=$(or $(CARGO_HOME),$(HOME)/.cargo)=/cargo
bin := $(CARGO_TARGET_DIR)/$(target)/release
version := $(shell cargo metadata --no-deps --locked --format-version 1 --manifest-path engine/Cargo.toml | jq -er '.packages[0].version')
# Bump the revision when publishing another build of the same Cargo version.
revision := 18
deb_name := $(package)_$(version)-$(revision)_amd64.deb
export LC_ALL := C

# The caller sets out and MUSL_COPYRIGHT, then packages the staged tree at $$root.
define stage
	umask 022
	export RUSTFLAGS="$${RUSTFLAGS:-} $(remap)"
	test -n "$(version)"
	test -s "$(MUSL_COPYRIGHT)" || { echo "Missing musl license at $(MUSL_COPYRIGHT)" >&2; exit 1; }
	mkdir -p "$(out)"
	dir=$$(mktemp -d "$(out)/stage.XXXXXXXX")
	trap 'rm -rf -- "$$dir"' EXIT
	root="$$dir/root"
	doc="$$root/usr/share/doc/$(package)"
	share="$$root/usr/share/airgap"
	units="$$root/usr/lib/systemd/system"
	install -d "$$root/usr/bin" "$$doc" "$$share/workstation" "$$units"
	for crate in engine console directory; do
		manifest="$$crate/Cargo.toml"
		if [[ "$$crate" == directory ]]; then manifest="tools/airgap-directory/Cargo.toml"; fi
		cargo build --manifest-path "$$manifest" --locked --release --target $(target)
		cargo metadata --manifest-path "$$manifest" --locked --format-version 1 --filter-platform $(target) > "$$dir/$$crate.json"
		jq -e '.resolve.root as $$id | .packages[] | select(.id == $$id) | .version == "$(version)"' "$$dir/$$crate.json" > /dev/null
		exe="$(bin)/airgap-$$crate"
		readelf -d "$$exe" > "$$dir/dynamic"
		if grep -q NEEDED "$$dir/dynamic"; then echo "$$exe is dynamically linked" >&2; exit 1; fi
		install -m755 "$$exe" "$$root/usr/bin/"
	done
	for unit in etc/systemd/system/airgap-*.{service,timer}; do
		case "$$unit" in
			*/airgap-engine-tree-*|*/airgap-workstation-request@.service|*/airgap-workstation-full@.service) dest="$$share/workstation" ;;
			*) dest="$$units" ;;
		esac
		install -m644 "$$unit" "$$dest/"
	done
	install -m644 etc/airgap/site.example.json etc/polkit-1/rules.d/50-airgap-console.rules "$$share/"
	install -m644 tools/hyperv-native.ps1 tools/airgap-forest-inventory.ps1 tools/airgap-directory/windows-recovery.ps1 "$$share/"
	install -m644 docs/*.md engine/NOTICE "$$doc/"
	install -d "$$doc/images"
	install -m644 docs/images/*.png "$$doc/images/"
	# Keep relative links usable offline, including examples outside the source docs tree.
	for file in console/src/paths.rs etc/airgap/site.example.json etc/systemd/system/airgap-*.{timer,service} tools/{airgap-forest-inventory.ps1,hyperv-native.ps1,gate.sh,airgap-ntfs/README.md}; do
		install -Dm644 "$$file" "$$doc/reference/$$file"
	done
	sed -i 's|](\.\./|](reference/|g' "$$doc/"*.md
	# Carry the license terms of the locked crates used by the static builds.
	jq -r '.packages[] | select(.source != null) | .manifest_path' "$$dir/"*.json | sort -u > "$$dir/deps"
	{
		echo "Source: https://github.com/heidrickla/airgap-backup-and-recovery"
		cat LICENSE engine/NOTICE "$(MUSL_COPYRIGHT)"
		shopt -s nocaseglob nullglob
		while IFS= read -r manifest; do
			dep=$$(dirname "$$manifest")
			licenses=("$$dep"/{LICENSE,COPYING,NOTICE,UNLICENSE}*)
			# The impl crate omits its workspace licenses. Both files in the
			# locked parent match rusticata/asn1-rs at the impl crate's a20e5f7.
			if [[ $${dep##*/} == asn1-rs-impl-0.2.0 ]]; then
				parent=$$(jq -er '.packages[] | select(.name == "asn1-rs" and .version == "0.7.2") | .manifest_path' "$$dir/console.json")
				licenses=("$${parent%/*}"/LICENSE-{APACHE,MIT})
			fi
			if (( !$${#licenses[@]} )); then echo "No license for $$(basename "$$dep")" >&2; exit 1; fi
			printf '\n\n%s\n' "$$(basename "$$dep")"
			cat "$${licenses[@]}"
		done < "$$dir/deps"
	} > "$$doc/copyright"
endef

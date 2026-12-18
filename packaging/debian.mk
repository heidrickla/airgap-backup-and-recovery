# Run make -f packaging/debian.mk check from the repository root.
SHELL := /bin/bash
.SHELLFLAGS := -euo pipefail -c
.ONESHELL:
.PHONY: deb check
package := airgap-backup-and-recovery
target := x86_64-unknown-linux-musl
export CARGO_TARGET_DIR ?= $(CURDIR)/target
export CC_x86_64_unknown_linux_musl ?= musl-gcc
export SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct)
# Avoid embedding the maintainer's home or checkout in release diagnostics.
export RUSTFLAGS := $(RUSTFLAGS) --remap-path-prefix=$(CURDIR)=/src/airgap --remap-path-prefix=$(shell rustc --print sysroot)=/rust --remap-path-prefix=$(or $(CARGO_HOME),$(HOME)/.cargo)=/cargo
MUSL_COPYRIGHT ?= /usr/share/doc/musl/copyright
out := $(CARGO_TARGET_DIR)/debian
bin := $(CARGO_TARGET_DIR)/$(target)/release
version := $(shell cargo metadata --no-deps --locked --format-version 1 --manifest-path engine/Cargo.toml | jq -er '.packages[0].version')
# Bump the revision when publishing another build of the same Cargo version.
revision := 17
name := $(package)_$(version)-$(revision)_amd64.deb
export LC_ALL := C

deb:
	umask 022
	test "$$(dpkg --print-architecture)" = amd64
	test -n "$(version)"
	mkdir -p "$(out)"
	dir=$$(mktemp -d "$(out)/stage.XXXXXXXX")
	trap 'rm -rf -- "$$dir"' EXIT
	root="$$dir/root"
	doc="$$root/usr/share/doc/$(package)"
	share="$$root/usr/share/airgap"
	units="$$root/usr/lib/systemd/system"
	install -d "$$root/DEBIAN" "$$root/usr/bin" "$$doc" "$$share/workstation" "$$units"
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
	install -m644 packaging/README.Debian "$$doc/"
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
	install -m644 packaging/control "$$root/DEBIAN/control"
	echo "Version: $(version)-$(revision)" >> "$$root/DEBIAN/control"
	echo "Installed-Size: $$(du -sk --apparent-size "$$root/usr" | cut -f1)" >> "$$root/DEBIAN/control"
	(cd "$$root" && find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums)
	dpkg-deb -Zxz --root-owner-group --build "$$root" "$$dir/$(name)"
	mv -f "$$dir/$(name)" "$(out)/$(name)"
	(cd "$(out)" && sha256sum "$(name)" > "$(name).sha256")
	echo "Built $(out)/$(name)"
	cat "$(out)/$(name).sha256"

check: deb
	dir=$$(mktemp -d "$(out)/smoke.XXXXXXXX")
	trap 'rm -rf -- "$$dir"' EXIT
	(cd "$(out)" && sha256sum -c "$(name).sha256")
	dpkg-deb -R "$(out)/$(name)" "$$dir"
	(cd "$$dir" && md5sum --quiet -c DEBIAN/md5sums)
	test ! -e "$$dir/etc"
	test ! -e "$$dir/usr/local"
	units="$$dir/usr/lib/systemd/system"
	test -f "$$units/airgap-console.service"
	test -f "$$units/airgap-engine-backup.service"
	test -f "$$units/airgap-updates.service"
	test -f "$$units/airgap-updates.timer"
	doc="$$dir/usr/share/doc/$(package)"
	for guide in docs/*.md; do
		cmp <(sed 's|](\.\./|](reference/|g' "$$guide") "$$doc/$${guide##*/}"
	done
	diff -r docs/images "$$doc/images"
	grep -hoE '\]\(reference/[^)#]+' "$$doc/"*.md | cut -c3- | sort -u > "$$dir/links"
	while IFS= read -r ref; do
		test -e "$$doc/$$ref" || { echo "Missing manual reference $$ref" >&2; exit 1; }
	done < "$$dir/links"
	test -f "$$dir/usr/share/airgap/workstation/airgap-engine-tree-backup.service"
	cmp tools/hyperv-native.ps1 "$$dir/usr/share/airgap/hyperv-native.ps1"
	cmp tools/airgap-forest-inventory.ps1 "$$dir/usr/share/airgap/airgap-forest-inventory.ps1"
	cmp tools/airgap-directory/windows-recovery.ps1 "$$dir/usr/share/airgap/windows-recovery.ps1"
	if grep -rl '/usr/local/bin/airgap-' "$$dir/usr/lib" "$$dir/usr/share/airgap"; then exit 1; fi
	for unit in etc/systemd/system/airgap-*.{service,timer}; do
		file=$$(basename "$$unit")
		installed="$$units/$$file"
		if [ ! -e "$$installed" ]; then installed="$$dir/usr/share/airgap/workstation/$$file"; fi
		cmp "$$unit" "$$installed"
	done
	for exe in engine console directory; do
		cmp "$(bin)/airgap-$$exe" "$$dir/usr/bin/airgap-$$exe"
		"$$dir/usr/bin/airgap-$$exe" --version | grep -Fx "airgap-$$exe $(version)"
	done
	"$$dir/usr/bin/airgap-directory" preview --help | grep -F 'airgap-directory preview PLAN'
	"$$dir/usr/bin/airgap-console" portable --help | grep -F 'airgap-console portable preview'
	"$$dir/usr/bin/airgap-console" setup --help | grep -F 'airgap-console setup --check'
	export AIRGAP_STATE_DIR="$$dir" AIRGAP_WORKERS_CONF="$$dir/workers.json" RAYON_NUM_THREADS=2
	"$$dir/usr/bin/airgap-engine" bench-hash --help | grep -F 'airgap-engine bench-hash'
	test ! -e "$$dir/workers.json"
	# Both workstation probes require successful help on stdout from the installed engine.
	"$$dir/usr/bin/airgap-engine" --help > "$$dir/commands"
	grep -qF 'airgap-engine tree-backup [--full-after LAST_RUN]' "$$dir/commands"
	grep -qF 'airgap-engine tree-rollup <run> <days>' "$$dir/commands"
	grep -qF 'airgap-engine tree-audit <run>' "$$dir/commands"
	"$$dir/usr/bin/airgap-engine" bench-hash
	now=$$(date +%s)
	printf '{"observed_at":%s,"job":{"phase":"running","started":%s,"read_bytes":333}}\n' "$$now" "$$now" | "$$dir/usr/bin/airgap-console" backup-progress receive "$$dir/readback.json"
	jq -e '.job.read_bytes == 333' "$$dir/readback.json"

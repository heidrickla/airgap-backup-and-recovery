# Run make -f packaging/debian.mk check from the repository root.
include packaging/package.mk
.PHONY: deb check
MUSL_COPYRIGHT ?= /usr/share/doc/musl/copyright
out := $(CARGO_TARGET_DIR)/debian
name := $(deb_name)

deb:
	test "$$(dpkg --print-architecture)" = amd64
	$(stage)
	install -m644 packaging/README.Debian "$$doc/"
	install -d "$$root/DEBIAN"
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

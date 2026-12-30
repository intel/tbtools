# Thunderbolt/USB4 debug tools
# Copyright (C) 2023, Intel Corporation

CARGO = cargo
CLANG = clang
INSTALL = install
LN = ln
RM = rm
RMDIR = rmdir

# Release build, uncomment for debug build
#CFLAGS =
#IFLAGS = --debug
CFLAGS = -r
IFLAGS =

BPF ?= $(if $(shell command -v $(CLANG) 2>/dev/null),1,0)
ifeq ($(BPF),1)
FEATURES = --features bpf
endif

# For buildroot, override $PREFIX if using something else
BR_HOME ?= $(HOME)/devel/buildroot
PREFIX ?= $(BR_HOME)/output/target/usr
# This is Python of the target, not the one used when building
PYTHON_SITE ?= $(wildcard $(PREFIX)/lib/python3.*/site-packages)
# Python expects this name on macOS too
PYTHON_MODULE = tbtools.abi3.so
PYTHON_LIB = libtbtools.$(if $(filter Darwin,$(shell uname -s)),dylib,so)
# Cargo adds the target to the path when cross-compiling
PYTHON_BUILD_DIR = target/$(if $(CARGO_BUILD_TARGET),$(CARGO_BUILD_TARGET)/)$(if $(filter -r --release,$(CFLAGS)),release,debug)

TOOLS = tbadapters tbauth tbdump tbget tblist tbmargin tbmonitor tbsb tbset tbstream tbtunnels tbtrace
SCRIPTS = tb-bandwidth.sh tx-compliance.sh
# These need the Python module
PYTHON_SCRIPTS = ber.py ber-selftest.py ber-test.py dp-tunnel-status.py nvm-version.py pcie-downstream-mapping.py reset-port.py

build:
	$(CARGO) build $(CFLAGS) $(FEATURES)

run:
	$(CARGO) run $(CFLAGS) $(FEATURES)

install-scripts:
	$(INSTALL) -d $(PREFIX)/share/tbtools/scripts
	$(foreach script, $(SCRIPTS), $(INSTALL) -m 0755 scripts/$(script) $(PREFIX)/share/tbtools/scripts/$(script);)

uninstall-scripts:
	$(foreach script, $(SCRIPTS), $(RM) -f $(PREFIX)/share/tbtools/scripts/$(script);)
	-$(RMDIR) $(PREFIX)/share/tbtools/scripts

install-completion:
	$(INSTALL) -d $(PREFIX)/share/bash-completion/completions
	$(INSTALL) -m 0644 scripts/tbtools-completion.bash $(PREFIX)/share/bash-completion/completions
	$(foreach tool, $(TOOLS), $(LN) -sf tbtools-completion.bash $(PREFIX)/share/bash-completion/completions/$(tool);)

uninstall-completion:
	$(foreach tool, $(TOOLS), $(RM) -f $(PREFIX)/share/bash-completion/completions/$(tool);)
	$(RM) -f $(PREFIX)/share/bash-completion/completions/tbtools-completion.bash

install-binaries:
	$(CARGO) install $(IFLAGS) $(FEATURES) --path . --root $(PREFIX)
	# Create convenient lstb symlink as well
	$(LN) -sf tblist $(PREFIX)/bin/lstb

uninstall-binaries:
	$(CARGO) uninstall --root $(PREFIX)
	$(RM) -f $(PREFIX)/bin/lstb

build-python:
	$(CARGO) build $(CFLAGS) $(FEATURES) --package tbtools-python --target-dir target
	# Allows using it without installing
	$(LN) -sf $(PYTHON_LIB) $(PYTHON_BUILD_DIR)/$(PYTHON_MODULE)

check-python-site:
	@test $(words $(PYTHON_SITE)) -eq 1 || \
		{ echo "Error: set PYTHON_SITE to the site-packages directory to use, found: $(or $(PYTHON_SITE),none)" 1>&2; exit 1; }

install-python: check-python-site build-python
	$(INSTALL) -d $(PYTHON_SITE)
	$(INSTALL) -m 0755 $(PYTHON_BUILD_DIR)/$(PYTHON_LIB) $(PYTHON_SITE)/$(PYTHON_MODULE)
	$(INSTALL) -d $(PREFIX)/share/tbtools/scripts
	$(foreach script, $(PYTHON_SCRIPTS), $(INSTALL) -m 0755 scripts/$(script) $(PREFIX)/share/tbtools/scripts/$(script);)
	$(INSTALL) -d $(PREFIX)/bin
	$(INSTALL) -m 0755 scripts/tbpy $(PREFIX)/bin/tbpy

uninstall-python:
	$(foreach site, $(PYTHON_SITE), $(RM) -f $(site)/$(PYTHON_MODULE);)
	$(foreach script, $(PYTHON_SCRIPTS), $(RM) -f $(PREFIX)/share/tbtools/scripts/$(script);)
	$(RM) -f $(PREFIX)/bin/tbpy

skip-python:
	@echo "Note: no Python in $(PREFIX), not installing the Python module"

install: install-binaries install-completion install-scripts $(if $(PYTHON_SITE),install-python,skip-python)

uninstall: uninstall-python uninstall-scripts uninstall-completion uninstall-binaries

clean:
	$(CARGO) clean

.PHONY: build run install clean build-python check-python-site install-python uninstall-python skip-python

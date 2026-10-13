# Offline vendor reset regression

Both board builders run `run.py` before writing a passing hardware manifest.
It compares reset generics in the routed XSA HWH, generated synthesis wrapper,
and XCI; checks PS FCLK0/RESET0_N, constant ties, and every AXI/slave reset route;
then compiles the installed AMD `proc_sys_reset_v5_0_17` VHDL and the emitted
wrapper with xvhdl/xvlog/xelab/xsim. It uses the vendor Unisim/XPM libraries and
`glbl`, with no replacement reset implementation.

The test checks boot, PS reset assertion/hold/release, loss and return of lock,
debug reset, and stable synchronized release within 128 cycles at 25 MHz. A
copied generated-wrapper mutant with the old active-low auxiliary reset tied
low must remain in reset. The emitted common peripheral reset feeds all AXI
interconnect reset pins and all attached slaves. Reset evidence records exact
configuration, routes, commands, source hashes, and log hashes.

On Nix hosts without `/usr/bin/gcc`, only xelab runs inside a bwrap process view:
the installed compiler bin directory is visible at `/usr/bin`, synthetic device
files are supplied, and only its new proof directory is writable. No host files
or tool installation are changed.

```sh
python3 fpga/board/reset-tests/run.py --hardware NEW_HARDWARE/fpga --out NEW_PROOF
python3 fpga/board/reset-tests/guard_refusals.py --out NEW_COPY_FIXTURE
```

The guard test uses copied source fixtures. It rejects edits to both Tcl files,
the loaded helper, FSBL Tcl, board/preset/pins/json/XDC, reset test inputs, hardware
source/artifact manifests, bit/XSA/FSBL/HWH, and additions to the packaged IP tree.
It never modifies frozen repository RTL or accesses physical hardware.

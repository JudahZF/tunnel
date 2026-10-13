# Place and route the RGMII MAC + disciplined clock timing harness with real
# pins at 125 MHz; no bitstream.
# Usage: vivado -mode batch -source implement.tcl -tclargs PART OUTPUT RXC_TAPS RXD_TAPS
# Writes reports, a routed checkpoint and result.json into OUTPUT (must be new).
set_param general.maxThreads 4
if {[llength $argv] != 4} { error "usage: implement.tcl PART OUTPUT RXC_TAPS RXD_TAPS" }
lassign $argv part output clock_taps taps
if {[llength [get_parts -quiet $part]] != 1} { error "unknown FPGA part: $part" }
foreach value [list $clock_taps $taps] {
    if {![string is integer -strict $value] || $value < 0 || $value > 31} { error "taps must be 0..31" }
}
set output [file normalize $output]
if {[file exists $output] && [llength [glob -nocomplain -directory $output *]] != 0} {
    error "output directory is not empty; refusing to overwrite it"
}
file mkdir $output
set here [file normalize [file dirname [info script]]]
set fpga [file normalize [file join $here .. ..]]
set sources [concat [lsort [glob [file join $fpga mac rtl *.sv]]] [lsort [glob [file join $fpga clock rtl *.sv]]] \
    [list [file join $here tunnel_mac_timing_top.sv]]]
read_verilog -sv $sources
synth_design -top tunnel_mac_timing_top -part $part -generic RXC_DELAY_TAPS=$clock_taps -generic RXD_DELAY_TAPS=$taps
read_xdc [file join $here timing_pins.xdc]
read_xdc [file join $here tunnel_rgmii.xdc]
opt_design
place_design
phys_opt_design
route_design

proc worst {kind args} {
    set paths [get_timing_paths -delay_type $kind -max_paths 1 {*}$args]
    if {[llength $paths] == 0} { return "null" }
    return [get_property SLACK [lindex $paths 0]]
}
set rx_in [get_ports {rgmii_rxd[*] rgmii_rx_ctl}]
set tx_out [get_ports {rgmii_txd[*] rgmii_tx_ctl}]
set mac [get_cells mac]
set summary [dict create \
    wns [worst max] whs [worst min] \
    rx_setup [worst max -from $rx_in] rx_hold [worst min -from $rx_in] \
    tx_setup [worst max -to $tx_out] tx_hold [worst min -to $tx_out] \
    cdc_rx_to_sys [worst max -from [get_clocks rgmii_rxc] -to [get_clocks -of_objects [get_pins mac/mac/transmitter/gmii_tx_en_reg/C]]] \
    cdc_sys_to_rx [worst max -from [get_clocks -of_objects [get_pins mac/mac/transmitter/gmii_tx_en_reg/C]] -to [get_clocks rgmii_rxc]] \
    sys_internal [worst max -from [get_clocks -of_objects [get_pins mac/mac/transmitter/gmii_tx_en_reg/C]] -to [get_clocks -of_objects [get_pins mac/mac/transmitter/gmii_tx_en_reg/C]]] \
    ptp_clock_setup [worst max -from [get_cells -hierarchical -filter {NAME =~ ptp_clock/* && IS_SEQUENTIAL}]] \
    ptp_clock_hold [worst min -from [get_cells -hierarchical -filter {NAME =~ ptp_clock/* && IS_SEQUENTIAL}]]]

report_timing_summary -delay_type min_max -report_unconstrained -max_paths 5 -file [file join $output timing.rpt]
report_timing -from $rx_in -delay_type min_max -max_paths 10 -nworst 1 -file [file join $output rgmii-rx.rpt]
report_timing -to $tx_out -delay_type min_max -max_paths 10 -nworst 1 -file [file join $output rgmii-tx.rpt]
report_clock_interaction -file [file join $output clock-interaction.rpt]
report_cdc -details -file [file join $output cdc.rpt]
report_utilization -file [file join $output utilization.rpt]
report_utilization -hierarchical -hierarchical_depth 4 -file [file join $output utilization-hierarchy.rpt]
report_drc -file [file join $output drc.rpt]
report_methodology -file [file join $output methodology.rpt]
check_timing -verbose -file [file join $output check_timing.rpt]
write_checkpoint [file join $output routed.dcp]

# MAC-only utilization (excludes the LFSR harness, MMCM and IDELAYCTRL).
proc count {filter} {
    return [llength [get_cells -hierarchical -quiet -filter "NAME =~ mac/* && IS_PRIMITIVE && ($filter)"]]
}
set utilization [dict create \
    lut [count {REF_NAME =~ LUT*}] \
    lutram [count {REF_NAME =~ RAM*M || REF_NAME =~ RAM*S || REF_NAME =~ RAM*X1*}] \
    register [count {REF_NAME =~ FD*}] \
    ramb36 [count {REF_NAME =~ RAMB36*}] \
    ramb18 [count {REF_NAME =~ RAMB18*}] \
    carry4 [count {REF_NAME == CARRY4}] \
    iddr [count {REF_NAME == IDDR}] oddr [count {REF_NAME == ODDR}] \
    idelay [count {REF_NAME == IDELAYE2}] bufio [count {REF_NAME == BUFIO}] bufr [count {REF_NAME == BUFR}]]

# RX sweep on the routed design: only the RXC IDELAYE2 tap changes.
set sweep {}
set clock_delay [get_cells -hierarchical -filter {REF_NAME == IDELAYE2 && NAME =~ */clock_delay.element}]
if {[llength $clock_delay] == 1} {
    for {set tap_value 0} {$tap_value < 32} {incr tap_value} {
        set_property IDELAY_VALUE $tap_value $clock_delay
        lappend sweep [format {{"rxc_taps":%d,"setup_ns":%s,"hold_ns":%s}} $tap_value \
            [worst max -from $rx_in] [worst min -from $rx_in]]
    }
    set_property IDELAY_VALUE $clock_taps $clock_delay
}

set json [open [file join $output result.json] w]
puts $json "{"
puts $json [format {  "part": "%s", "rxc_delay_taps": %d, "rxd_delay_taps": %d, "system_clock_ns": 8.0,} $part $clock_taps $taps]
puts $json {  "assumed_phy": "no PHY internal delays: RX edge-aligned (skew +/-0.5 ns), TX centre-aligned by a 90 degree TXC (PHY setup/hold 1.0 ns)",}
set fields {}
dict for {key value} $summary { lappend fields [format {"%s": %s} $key $value] }
puts $json "  \"slack_ns\": {[join $fields {, }]},"
set fields {}
dict for {key value} $utilization { lappend fields [format {"%s": %s} $key $value] }
puts $json "  \"mac_cells\": {[join $fields {, }]},"
puts $json "  \"idelay_sweep\": \[[join $sweep {, }]\]"
puts $json "}"
close $json
puts "MAC_TIMING: part=$part rxc_taps=$clock_taps rxd_taps=$taps wns=[dict get $summary wns] whs=[dict get $summary whs]"
if {[dict get $summary wns] < 0 || [dict get $summary whs] < 0} { error "timing not met on $part" }

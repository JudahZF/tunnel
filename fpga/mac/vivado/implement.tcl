# Place and route the Qubit 2 harness (two RGMII MACs + disciplined clock,
# 125 MHz from the 25 MHz reference) on the board plan's pins; no bitstream.
# Usage: vivado -mode batch -source implement.tcl -tclargs PART OUTPUT TX_MODE RX_SHIFT_NS
#   TX_MODE aligned (PHY TX delay off, 90 degree TXC) or shifted (PHY TX delay on)
#   RX_SHIFT_NS PHY RX delay for the final report: 0 (aligned) or 0.25 .. 4.00
# After routing, the script sweeps the PHY RX delay and the RXC and RXD
# IDELAYE2 taps of each port, picks the most balanced taps for RX_SHIFT_NS,
# then writes reports and result.json into OUTPUT (must be new).
set_param general.maxThreads 4
if {[llength $argv] != 4} { error "usage: implement.tcl PART OUTPUT TX_MODE RX_SHIFT_NS" }
lassign $argv part output tx_mode final_shift
if {[llength [get_parts -quiet $part]] != 1} { error "unknown FPGA part: $part" }
if {$tx_mode ni {aligned shifted}} { error "TX_MODE must be aligned or shifted" }
if {![string is double -strict $final_shift] || $final_shift < 0 || $final_shift > 4} { error "RX_SHIFT_NS must be 0..4" }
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
set txc_shift [expr {$tx_mode eq "aligned" ? 2 : 0}]
synth_design -top tunnel_mac_timing_top -part $part -generic TXC_SHIFT_NS=$txc_shift
read_xdc [file join $here qubit2_pins.xdc]
source [file join $here tunnel_rgmii.tcl]
set ports {a b}
foreach prefix $ports {
    tunnel_rgmii_constraints rgmii_$prefix port_$prefix/mac $final_shift $tx_mode
}
opt_design
place_design
phys_opt_design
route_design

proc worst {kind args} {
    set paths [get_timing_paths -delay_type $kind -max_paths 1 {*}$args]
    if {[llength $paths] == 0} { return "null" }
    return [get_property SLACK [lindex $paths 0]]
}
proc rx_slack {prefix} {
    set from [get_ports [list rgmii_${prefix}_rxd[*] rgmii_${prefix}_rx_ctl]]
    return [list [worst max -from $from] [worst min -from $from]]
}

# ---- Post-route sweep: PHY RX delay x {RXC taps, RXD taps}, per port ----
set shifts {0 0.5 1.0 1.5 2.0 2.5}
set sweep {}
set choice [dict create]
foreach prefix $ports {
    set mac port_$prefix/mac
    set clock_delay [get_cells $mac/rx_io/clock_delay.element]
    set data_delays {}
    for {set lane 0} {$lane < 5} {incr lane} {
        lappend data_delays [get_cells "$mac/rx_io/lane\[$lane\].delay.element"]
    }
    if {[llength $clock_delay] != 1 || [llength $data_delays] != 5} { error "IDELAYE2 cells not found for $prefix" }
    set best_margin -1e9
    foreach shift $shifts {
        tunnel_rgmii_rx_delay rgmii_$prefix $shift
        foreach kind {rxc rxd} {
            set passing {}
            set points {}
            for {set tap 0} {$tap < 32} {incr tap} {
                set_property IDELAY_VALUE [expr {$kind eq "rxc" ? $tap : 0}] $clock_delay
                set_property IDELAY_VALUE [expr {$kind eq "rxd" ? $tap : 0}] $data_delays
                lassign [rx_slack $prefix] setup hold
                lappend points [format {[%d,%s,%s]} $tap $setup $hold]
                if {$setup >= 0 && $hold >= 0} { lappend passing $tap }
                set margin [expr {min($setup, $hold)}]
                if {$shift == $final_shift && $margin > $best_margin} {
                    set best_margin $margin
                    dict set choice $prefix [list $kind $tap $setup $hold]
                }
            }
            lappend sweep [format {{"port":"%s","phy_rx_delay_ns":%s,"tap_kind":"%s","passing_taps":[%s],"points_tap_setup_hold":[%s]}} \
                $prefix $shift $kind [join $passing ,] [join $points ,]]
        }
    }
    # Apply the most balanced taps for the final PHY RX delay.
    tunnel_rgmii_rx_delay rgmii_$prefix $final_shift
    lassign [dict get $choice $prefix] kind tap
    set_property IDELAY_VALUE [expr {$kind eq "rxc" ? $tap : 0}] $clock_delay
    set_property IDELAY_VALUE [expr {$kind eq "rxd" ? $tap : 0}] $data_delays
}

# ---- Final reports with the chosen taps ----
set sys [get_clocks -of_objects [get_pins {port_a/mac/tx_io/lane[0].launch/C}]]
set summary [dict create wns [worst max] whs [worst min] \
    sys_internal [worst max -from $sys -to $sys] \
    ptp_clock_setup [worst max -from [get_cells -hierarchical -filter {NAME =~ ptp_clock/* && IS_SEQUENTIAL}]]]
foreach prefix $ports {
    lassign [rx_slack $prefix] setup hold
    set tx_out [get_ports [list rgmii_${prefix}_txd[*] rgmii_${prefix}_tx_ctl]]
    dict set summary ${prefix}_rx_setup $setup
    dict set summary ${prefix}_rx_hold $hold
    dict set summary ${prefix}_tx_setup [worst max -to $tx_out]
    dict set summary ${prefix}_tx_hold [worst min -to $tx_out]
    dict set summary ${prefix}_cdc_rx_to_sys [worst max -from [get_clocks rgmii_${prefix}_rxc] -to $sys]
    report_timing -from [get_ports [list rgmii_${prefix}_rxd[*] rgmii_${prefix}_rx_ctl]] -delay_type min_max \
        -max_paths 10 -nworst 1 -file [file join $output rgmii-$prefix-rx.rpt]
    report_timing -to $tx_out -delay_type min_max -max_paths 10 -nworst 1 -file [file join $output rgmii-$prefix-tx.rpt]
}
report_timing_summary -delay_type min_max -report_unconstrained -max_paths 5 -file [file join $output timing.rpt]
report_clock_interaction -file [file join $output clock-interaction.rpt]
report_cdc -details -file [file join $output cdc.rpt]
report_utilization -file [file join $output utilization.rpt]
report_utilization -hierarchical -hierarchical_depth 4 -file [file join $output utilization-hierarchy.rpt]
report_drc -file [file join $output drc.rpt]
report_methodology -file [file join $output methodology.rpt]
check_timing -verbose -file [file join $output check_timing.rpt]
write_checkpoint [file join $output routed.dcp]

set json [open [file join $output result.json] w]
puts $json "{"
puts $json [format {  "part": "%s", "tx_mode": "%s", "phy_rx_delay_ns": %s, "system_clock_ns": 8.0, "reference_mhz": 25,} \
    $part $tx_mode $final_shift]
puts $json {  "phy": "TI DP83867IR, SNLS484J section 6.9; RX skew +/-0.5 ns aligned, +/-0.8 ns shifted; TX aligned: TskewR 1.0..2.6 ns; TX shifted: TskewT +/-0.5 ns",}
set fields {}
foreach prefix $ports {
    lassign [dict get $choice $prefix] kind tap setup hold
    lappend fields [format {"%s": {"tap_kind": "%s", "taps": %d}} $prefix $kind $tap]
}
puts $json "  \"chosen_taps\": {[join $fields {, }]},"
set fields {}
dict for {key value} $summary { lappend fields [format {"%s": %s} $key $value] }
puts $json "  \"slack_ns\": {[join $fields {, }]},"
puts $json "  \"rx_sweep\": \[\n    [join $sweep ",\n    "]\n  \]"
puts $json "}"
close $json
puts "MAC_TIMING: part=$part tx=$tx_mode rx_shift=$final_shift wns=[dict get $summary wns] whs=[dict get $summary whs]"
if {[dict get $summary wns] < 0 || [dict get $summary whs] < 0} { error "timing not met on $part" }

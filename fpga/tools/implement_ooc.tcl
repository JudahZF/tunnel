# Reference-device implementation of the test IP, without board pin assignments.
# Usage: vivado -mode batch -source implement_ooc.tcl -tclargs PART PERIOD_NS OUTPUT ?CHANNELS?
if {[llength $argv] != 3 && [llength $argv] != 4} {
    error "expected explicit FPGA part, clock period in ns, new output directory, and optional channels"
}
lassign $argv part period output channels
if {$channels eq ""} { set channels 2 }
if {![string is integer -strict $channels] || $channels < 1 || $channels > 161} {
    error "N3 channel count must be 1..161"
}
if {![string is double -strict $period] || $period <= 0} { error "clock period must be positive" }
if {[llength [get_parts -quiet $part]] != 1} { error "unknown or ambiguous FPGA part: $part" }
set output [file normalize $output]
if {[file exists $output] && [llength [glob -nocomplain -directory $output *]] != 0} {
    error "output directory is not empty; refusing to overwrite it"
}
file mkdir $output
set fpga [file normalize [file join [file dirname [info script]] ..]]
set sources [concat [list [file join $fpga board tunnel_media_axi.sv]] [lsort [glob [file join $fpga rtl *.sv]]]]
read_verilog -sv $sources
synth_design -top tunnel_media_axi -part $part -mode out_of_context -generic CHANNELS=$channels
create_clock -name test_clk -period $period [get_ports clk]
# Virtual synchronous I/O budgets: 2..5 ns input delay, 0..5 ns output delay.
# These are explicit reference assumptions, not board XDC or PS timing proof.
set inputs [get_ports -filter {DIRECTION == IN && NAME != clk}]
set_input_delay -clock test_clk -min 2 $inputs
set_input_delay -clock test_clk -max 5 $inputs
set_output_delay -clock test_clk -min 0 [all_outputs]
set_output_delay -clock test_clk -max 5 [all_outputs]
opt_design
place_design
phys_opt_design
route_design
# One bounded post-route pass can close marginal paths without changing RTL.
set post_route_optimized false
set initial_setup [get_timing_paths -max_paths 1 -delay_type max]
set initial_hold [get_timing_paths -max_paths 1 -delay_type min]
if {[llength $initial_setup] == 0 || [llength $initial_hold] == 0} { error "timing paths are absent" }
set initial_wns [get_property SLACK $initial_setup]
set initial_whs [get_property SLACK $initial_hold]
if {$initial_wns < 0 || $initial_whs < 0} {
    report_timing_summary -delay_type min_max -file [file join $output initial-timing.rpt]
    phys_opt_design -directive AggressiveExplore
    route_design -directive Explore
    set post_route_optimized true
}
report_utilization -file [file join $output utilization.rpt]
report_timing_summary -delay_type min_max -report_unconstrained -file [file join $output timing.rpt]
report_timing -delay_type max -max_paths 10 -file [file join $output setup-paths.rpt]
report_drc -file [file join $output drc.rpt]
check_timing -verbose -file [file join $output check_timing.rpt]
write_checkpoint [file join $output tunnel_media_test_routed.dcp]
set setup [get_timing_paths -max_paths 1 -delay_type max]
set hold [get_timing_paths -max_paths 1 -delay_type min]
if {[llength $setup] == 0 || [llength $hold] == 0} { error "timing paths are absent" }
set wns [get_property SLACK $setup]
set whs [get_property SLACK $hold]
set result [open [file join $output result.json] w]
puts $result [format {{"part":"%s","channels":%s,"period_ns":%s,"input_min_ns":2,"input_max_ns":5,"output_min_ns":0,"output_max_ns":5,"initial_setup_slack_ns":%s,"initial_hold_slack_ns":%s,"post_route_optimized":%s,"setup_slack_ns":%s,"hold_slack_ns":%s}} $part $channels $period $initial_wns $initial_whs $post_route_optimized $wns $whs]
close $result
puts "REFERENCE_IP_TIMING: part=$part period_ns=$period setup_slack_ns=$wns hold_slack_ns=$whs"
puts "No bitstream: board, PS integration, physical clocks, XDC and full image remain separate gates."
if {$wns < 0 || $whs < 0} { error "reference test IP did not meet the requested timing" }

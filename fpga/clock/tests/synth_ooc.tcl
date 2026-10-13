# Optional implementation evidence for this module only; no board pin map.
if {[llength $argv] != 3} { error "usage: synth_ooc.tcl PART REF_HZ OUTPUT" }
lassign $argv part reference output
set output [file normalize $output]
file mkdir $output
set root [file normalize [file join [file dirname [info script]] ../../..]]
read_verilog -sv [file join $root fpga/clock/rtl/tunnel_timestamp_queue.sv]
read_verilog -sv [file join $root fpga/clock/rtl/tunnel_clock_frequency.sv]
read_verilog -sv [file join $root fpga/clock/rtl/tunnel_clock_initialize.sv]
read_verilog -sv [file join $root fpga/clock/rtl/tunnel_disciplined_clock.sv]
synth_design -top tunnel_disciplined_clock -part $part -mode out_of_context -generic REF_HZ=$reference
create_clock -name fabric -period [expr {1e9 / $reference}] [get_ports clk]
set_false_path -from [get_ports rst]
# A synchronous upstream register uses the same fabric clock insertion. The
# OOC port delays model a 2 ns launch offset; the integrated bridge must replace
# these abstract I/O constraints with its actual same-clock register paths.
set_input_delay 2 -clock fabric [get_ports -filter {DIRECTION == IN && NAME != clk && NAME != rst}]
set_output_delay 0 -clock fabric [all_outputs]
opt_design
report_utilization -file [file join $output utilization-synth.rpt]
place_design
route_design
report_utilization -file [file join $output utilization.rpt]
report_timing_summary -file [file join $output timing.rpt]
write_checkpoint -force [file join $output clock-routed.dcp]
set setup [get_timing_paths -delay_type max -max_paths 1]
set slack [get_property SLACK $setup]
set hold [get_timing_paths -delay_type min -max_paths 1]
set hold_slack [get_property SLACK $hold]
set file [open [file join $output result.json] w]
puts $file "{\"part\":\"$part\",\"reference_hz\":$reference,\"wns_ns\":$slack,\"whs_ns\":$hold_slack,\"input_delay_ns\":2,\"output_delay_ns\":0,\"board_pins_assigned\":false}"
close $file
if {$slack < 0} { error "clock reference route misses timing: $slack ns" }
if {$hold_slack < 0} { error "clock reference route misses hold: $hold_slack ns" }

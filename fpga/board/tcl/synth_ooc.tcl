# Unconstrained out-of-context synthesis only; deliberately does not emit a bitstream.
set script_path [file normalize [info script]]
source [file join [file dirname $script_path] common.tcl]
lassign [board_setup $argv $script_path] part output board
synth_design -top tunnel_media_axi -part $part -mode out_of_context
write_checkpoint [file join $output tunnel_media_axi.dcp]
write_verilog -mode funcsim [file join $output tunnel_media_axi_netlist.v]
report_utilization -file [file join $output utilization.rpt]
report_drc -file [file join $output synthesis_drc.rpt]
report_timing_summary -report_unconstrained -file [file join $output UNCONSTRAINED_timing.rpt]
puts "Synthesis only. No real clock/XDC constraints, placement, routing or timing gate has passed."
close_project

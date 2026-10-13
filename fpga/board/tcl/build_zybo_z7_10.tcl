# Complete PS+PL logic test image for the user-selected Zybo Z7-10.
# Usage: vivado -mode batch -source build_zybo_z7_10.tcl -tclargs IP_DIR NEW_OUTPUT
if {[llength $argv] != 2} { error "expected packaged IP directory and new output directory" }
lassign $argv ip_root output
set ip_root [file normalize $ip_root]
set output [file normalize $output]
if {![file isfile [file join $ip_root component.xml]]} { error "packaged IP is absent" }
if {[file exists $output]} { error "refusing to overwrite board output: $output" }
file mkdir $output
set fpga [file normalize [file join [file dirname [info script]] ../..]]
set board [file join $fpga board zybo-z7-10]
set part xc7z010clg400-1
set_param general.maxThreads 4
set_param board.repoPaths [list [file join $board board_files]]
create_project tunnel_zybo $output -part $part
set_property board_part digilentinc.com:zybo-z7-10:part0:1.2 [current_project]
set_property target_language Verilog [current_project]
set_property ip_repo_paths [list $ip_root] [current_project]
update_ip_catalog
add_files -fileset constrs_1 [file join $board tunnel.xdc]
create_bd_design system
set_property synth_checkpoint_mode None [get_files system.bd]
create_bd_cell -type ip -vlnv xilinx.com:ip:processing_system7:5.5 ps7
apply_bd_automation -rule xilinx.com:bd_rule:processing_system7 -config {
    make_external "FIXED_IO, DDR" apply_board_preset "1" Master "Disable" Slave "Disable"
} [get_bd_cells ps7]
set_property -dict [list CONFIG.PCW_FPGA0_PERIPHERAL_FREQMHZ {25.000000} \
    CONFIG.PCW_USE_M_AXI_GP0 {1} CONFIG.PCW_USE_S_AXI_HP0 {0} \
    CONFIG.PCW_USE_FABRIC_INTERRUPT {0} CONFIG.PCW_GPIO_EMIO_GPIO_ENABLE {1} \
    CONFIG.PCW_GPIO_EMIO_GPIO_IO {1} CONFIG.PCW_GPIO_PERIPHERAL_ENABLE {1}] [get_bd_cells ps7]
create_bd_cell -type ip -vlnv xilinx.com:ip:proc_sys_reset:5.0 reset
# PS FCLK_RESET0_N is active low; the unused auxiliary input is tied low.
set_property -dict [list CONFIG.C_EXT_RESET_HIGH {0} CONFIG.C_AUX_RESET_HIGH {1}] [get_bd_cells reset]
create_bd_cell -type ip -vlnv xilinx.com:ip:xlconstant:1.1 zero
create_bd_cell -type ip -vlnv xilinx.com:ip:xlconstant:1.1 one
set_property CONFIG.CONST_VAL 0 [get_bd_cells zero]
set_property CONFIG.CONST_VAL 1 [get_bd_cells one]
connect_bd_net [get_bd_pins ps7/FCLK_CLK0] [get_bd_pins reset/slowest_sync_clk]
connect_bd_net [get_bd_pins ps7/FCLK_RESET0_N] [get_bd_pins reset/ext_reset_in]
connect_bd_net [get_bd_pins zero/dout] [get_bd_pins reset/aux_reset_in] \
    [get_bd_pins reset/mb_debug_sys_rst] [get_bd_pins ps7/GPIO_I]
connect_bd_net [get_bd_pins one/dout] [get_bd_pins reset/dcm_locked]
create_bd_port -dir O eth_rst_b
connect_bd_net [get_bd_pins ps7/GPIO_O] [get_bd_ports eth_rst_b]
create_bd_cell -type ip -vlnv quanta.local:tunnel:tunnel_media_axi:1.0 media
set_property -dict [list CONFIG.CHANNELS {2} CONFIG.PACKET_SAMPLES {3} \
    CONFIG.LATENCY_SAMPLES {16} CONFIG.RATE_HZ {96000} CONFIG.RING_SLOTS {16}] [get_bd_cells media]
create_bd_cell -type ip -vlnv xilinx.com:ip:axi_interconnect:2.1 control_bus
set_property CONFIG.NUM_MI 1 [get_bd_cells control_bus]
connect_bd_intf_net [get_bd_intf_pins ps7/M_AXI_GP0] [get_bd_intf_pins control_bus/S00_AXI]
connect_bd_intf_net [get_bd_intf_pins control_bus/M00_AXI] [get_bd_intf_pins media/s_axi]
foreach p {ps7/M_AXI_GP0_ACLK control_bus/ACLK control_bus/S00_ACLK control_bus/M00_ACLK media/clk} {
    connect_bd_net [get_bd_pins ps7/FCLK_CLK0] [get_bd_pins $p]
}
foreach p {control_bus/ARESETN control_bus/S00_ARESETN control_bus/M00_ARESETN media/aresetn} {
    connect_bd_net [get_bd_pins reset/peripheral_aresetn] [get_bd_pins $p]
}
set segment [get_bd_addr_segs media/s_axi/*]
if {[llength $segment] != 1} { error "expected one media register segment" }
assign_bd_address -offset 0x43c10000 -range 4096 -target_address_space [get_bd_addr_spaces ps7/Data] $segment
validate_bd_design
save_bd_design
write_bd_tcl -force [file join $output system-generated.tcl]
set bd_file [get_files */system.bd]
add_files -norecurse [make_wrapper -files $bd_file -top]
set_property top system_wrapper [current_fileset]
generate_target all $bd_file
update_compile_order -fileset sources_1
launch_runs synth_1 -jobs 1
wait_on_run synth_1
if {[get_property PROGRESS [get_runs synth_1]] ne "100%"} { error "board synthesis failed" }
launch_runs impl_1 -to_step route_design -jobs 1
wait_on_run impl_1
if {[get_property PROGRESS [get_runs impl_1]] ne "100%"} { error "board implementation failed" }
open_run impl_1
report_utilization -file [file join $output utilization.rpt]
report_timing_summary -delay_type min_max -report_unconstrained -file [file join $output timing.rpt]
report_timing -delay_type max -max_paths 10 -file [file join $output setup-paths.rpt]
report_drc -file [file join $output drc.rpt]
check_timing -verbose -file [file join $output check-timing.rpt]
set setup [get_timing_paths -max_paths 1 -delay_type max]
set hold [get_timing_paths -max_paths 1 -delay_type min]
if {[llength $setup] == 0 || [llength $hold] == 0} { error "board timing paths absent" }
set wns [get_property SLACK $setup]
set whs [get_property SLACK $hold]
set all_drc [llength [get_drc_violations -quiet]]
set drc_errors [llength [get_drc_violations -quiet -filter {SEVERITY == Error}]]
if {$wns <= 0 || $whs <= 0 || $all_drc != 0} {
    error "board gates failed: setup=$wns hold=$whs DRC_errors=$drc_errors"
}
set checks [open [file join $output check-timing.rpt] r]
set check_text [read $checks]
close $checks
foreach {whole count} [regexp -all -inline -line {^\d+\. checking \S+ \((\d+)\)} $check_text] {
    if {$count != 0} { error "check_timing failure: $whole" }
}
write_checkpoint [file join $output tunnel_zybo_z7_10_routed.dcp]
# Hardware export requires the implementation run's bitstream step to finish.
close_design
launch_runs impl_1 -to_step write_bitstream -jobs 1
wait_on_run impl_1
if {[get_property PROGRESS [get_runs impl_1]] ne "100%"} { error "board bitstream generation failed" }
open_run impl_1
file copy [file join $output tunnel_zybo.runs impl_1 system_wrapper.bit] [file join $output tunnel_zybo_z7_10.bit]
write_hw_platform -fixed -include_bit -force -file [file join $output tunnel_zybo_z7_10.xsa]
set result [open [file join $output result.json] w]
puts $result [format {{"part":"%s","board_part":"digilentinc.com:zybo-z7-10:part0:1.2","clock_hz":25000000,"axi_address":"0x43c10000","axi_bytes":4096,"channels":2,"setup_slack_ns":%s,"hold_slack_ns":%s,"drc_violations":%s,"drc_errors":%s,"physical_hardware_tested":false}} $part $wns $whs $all_drc $drc_errors]
close $result
puts "PASS ZYBO_Z7_10_BOARD_BUILD: setup=$wns hold=$whs DRC_errors=$drc_errors"
close_project

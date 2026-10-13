# Isolated PS+PL bench. This creates files, never opens/programs hardware.
if {[llength $argv] != 4} { error "expected MEDIA_IP FROZEN_RTL NEW_OUTPUT INCLUDE_MEDIA" }
lassign $argv media_ip frozen_rtl output include_media
set media_ip [file normalize $media_ip]
set frozen_rtl [file normalize $frozen_rtl]
set output [file normalize $output]
if {[file exists $output]} { error "refusing existing output: $output" }
if {$include_media ni {0 1}} { error "INCLUDE_MEDIA must be 0 or 1" }
file mkdir $output
set part xc7z010clg400-1
set fpga [file normalize [file join [file dirname [info script]] ../..]]
set board [file join $fpga board zybo-z7-10]
set_param general.maxThreads 4
set_param board.repoPaths [list [file join $board board_files]]
proc package_bench {name frozen_rtl output part} {
    create_project package_$name [file join $output package_$name] -part $part
    add_files -norecurse [glob -directory $frozen_rtl *.sv]
    set_property file_type SystemVerilog [get_files *.sv]
    set_property top tunnel_$name [current_fileset]
    update_compile_order -fileset sources_1
    ipx::package_project -root_dir [file join $output ip_$name] -vendor quanta.local -library tunnel -taxonomy /UserIP -import_files -set_current true
    set core [ipx::current_core]
    set_property name tunnel_$name $core
    set_property version 1.0 $core
    set_property display_name "Tunnel $name logic bench" $core
    set_property description "PS controlled logic bench ABI 1.0; no physical MAC/PHY/PTP accuracy" $core
# Vivado infers this lowercase interface, memory map and address block from the ports.
# Reuse them: IP-XACT names that differ only in case are not distinct memory maps.
set bus_name s_axi
set bus [ipx::get_bus_interfaces $bus_name -of_objects $core]
if {[llength $bus] == 0} { set bus [ipx::add_bus_interface $bus_name $core] }
set_property abstraction_type_vlnv xilinx.com:interface:aximm_rtl:1.0 $bus
set_property bus_type_vlnv xilinx.com:interface:aximm:1.0 $bus
set_property interface_mode slave $bus
foreach signal {AWADDR AWPROT AWVALID AWREADY WDATA WSTRB WVALID WREADY BRESP BVALID BREADY ARADDR ARPROT ARVALID ARREADY RDATA RRESP RVALID RREADY} {
    set map [ipx::get_port_maps $signal -of_objects $bus]
    if {[llength $map] == 0} { set map [ipx::add_port_map $signal $bus] }
    set_property physical_name s_axi_[string tolower $signal] $map
}
foreach {name value} {PROTOCOL AXI4LITE DATA_WIDTH 32 ADDR_WIDTH 12 READ_WRITE_MODE READ_WRITE} {
    set p [ipx::get_bus_parameters $name -of_objects $bus]
    if {[llength $p] == 0} { set p [ipx::add_bus_parameter $name $bus] }
    set_property value $value $p
}
set memory [ipx::get_memory_maps $bus_name -of_objects $core]
if {[llength $memory] == 0} { set memory [ipx::add_memory_map $bus_name $core] }
if {[llength [ipx::get_memory_maps -of_objects $core]] != 1} {
    error "expected exactly one AXI slave memory map"
}
set block [ipx::get_address_blocks -of_objects $memory]
if {[llength $block] == 0} { set block [ipx::add_address_block registers $memory] }
if {[llength $block] != 1} { error "expected exactly one AXI register address block" }
set_property base_address 0 $block
set_property range 4096 $block
set_property width 32 $block
set_property usage register $block
set_property access read-write $block
set_property slave_memory_map_ref $bus_name $bus
foreach {name kind} {clk clock aresetn reset} {
    set interface [ipx::get_bus_interfaces $name -of_objects $core]
    if {[llength $interface] == 0} { set interface [ipx::add_bus_interface $name $core] }
    set_property abstraction_type_vlnv xilinx.com:signal:${kind}_rtl:1.0 $interface
    set_property bus_type_vlnv xilinx.com:signal:${kind}:1.0 $interface
    set_property interface_mode slave $interface
    set logical [expr {$kind eq "clock" ? "CLK" : "RST"}]
    set map [ipx::get_port_maps $logical -of_objects $interface]
    if {[llength $map] == 0} { set map [ipx::add_port_map $logical $interface] }
    set_property physical_name $name $map
    if {$kind eq "clock"} { set parameters [list ASSOCIATED_BUSIF $bus_name ASSOCIATED_RESET aresetn] } \
    else { set parameters {POLARITY ACTIVE_LOW} }
    foreach {pname value} $parameters {
        set p [ipx::get_bus_parameters $pname -of_objects $interface]
        if {[llength $p] == 0} { set p [ipx::add_bus_parameter $pname $interface] }
        set_property value $value $p
    }
}
ipx::create_xgui_files $core
ipx::update_checksums $core
ipx::check_integrity $core
ipx::save_core $core
    close_project
}
package_bench clockbench $frozen_rtl $output $part
package_bench netloop $frozen_rtl $output $part
create_project tunnel_zybo [file join $output project] -part $part
set_property board_part digilentinc.com:zybo-z7-10:part0:1.2 [current_project]
set_property target_language Verilog [current_project]
set_property ip_repo_paths [list $media_ip [file join $output ip_clockbench] [file join $output ip_netloop]] [current_project]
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
set slaves {clockbench netloop}
if {$include_media} {
    create_bd_cell -type ip -vlnv quanta.local:tunnel:tunnel_media_axi:1.0 media
    set_property -dict [list CONFIG.CHANNELS {2} CONFIG.PACKET_SAMPLES {3} CONFIG.LATENCY_SAMPLES {16} CONFIG.RATE_HZ {96000} CONFIG.RING_SLOTS {16}] [get_bd_cells media]
    set slaves [linsert $slaves 0 media]
}
create_bd_cell -type ip -vlnv quanta.local:tunnel:tunnel_clockbench:1.0 clockbench
create_bd_cell -type ip -vlnv quanta.local:tunnel:tunnel_netloop:1.0 netloop
connect_bd_net [get_bd_pins clockbench/live_now_ns] [get_bd_pins netloop/live_now_ns]
connect_bd_net [get_bd_pins clockbench/timeline_flush] [get_bd_pins netloop/timeline_flush]
create_bd_cell -type ip -vlnv xilinx.com:ip:axi_interconnect:2.1 control_bus
set_property CONFIG.NUM_MI [llength $slaves] [get_bd_cells control_bus]
connect_bd_intf_net [get_bd_intf_pins ps7/M_AXI_GP0] [get_bd_intf_pins control_bus/S00_AXI]
foreach p {ps7/M_AXI_GP0_ACLK control_bus/ACLK control_bus/S00_ACLK} {
    connect_bd_net [get_bd_pins ps7/FCLK_CLK0] [get_bd_pins $p]
}
foreach p {control_bus/ARESETN control_bus/S00_ARESETN} {
    connect_bd_net [get_bd_pins reset/peripheral_aresetn] [get_bd_pins $p]
}
set mi 0
foreach slave $slaves {
    set port [format M%02d $mi]
    connect_bd_intf_net [get_bd_intf_pins control_bus/${port}_AXI] [get_bd_intf_pins $slave/s_axi]
    connect_bd_net [get_bd_pins ps7/FCLK_CLK0] [get_bd_pins control_bus/${port}_ACLK] [get_bd_pins $slave/clk]
    connect_bd_net [get_bd_pins reset/peripheral_aresetn] [get_bd_pins control_bus/${port}_ARESETN] [get_bd_pins $slave/aresetn]
    set segment [get_bd_addr_segs $slave/s_axi/*]
    if {[llength $segment] != 1} { error "expected one 4-KiB segment for $slave" }
    set address [dict get {media 0x43c10000 clockbench 0x43c11000 netloop 0x43c12000} $slave]
    assign_bd_address -offset $address -range 4096 -target_address_space [get_bd_addr_spaces ps7/Data] $segment
    incr mi
}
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
write_checkpoint [file join $output tunnel_zybo_z7_10_routed.dcp]
# Hardware export requires the implementation run's bitstream step to finish.
close_design
launch_runs impl_1 -to_step write_bitstream -jobs 1
wait_on_run impl_1
if {[get_property PROGRESS [get_runs impl_1]] ne "100%"} { error "board bitstream generation failed" }
open_run impl_1
file copy [file join  $output project tunnel_zybo.runs impl_1 system_wrapper.bit] [file join $output tunnel_zybo_z7_10.bit]
write_hw_platform -fixed -include_bit -force -file [file join $output tunnel_zybo_z7_10.xsa]
set checks [open [file join $output check-timing.rpt] r]
set check_text [read $checks]
close $checks
foreach {whole count} [regexp -all -inline -line {^\d+\. checking \S+ \((\d+)\)} $check_text] {
    if {$count != 0} { error "check_timing failure: $whole" }
}
set result [open [file join $output result.json] w]
puts $result [format {{"part":"%s","clock_hz":25000000,"include_media":%s,"setup_slack_ns":%s,"hold_slack_ns":%s,"drc_violations":%s,"physical_hardware_tested":false}} $part $include_media $wns $whs $all_drc]
close $result
puts "PASS ZYBO_Z7_10_BOARD_BUILD: setup=$wns hold=$whs DRC_errors=$drc_errors"
close_project

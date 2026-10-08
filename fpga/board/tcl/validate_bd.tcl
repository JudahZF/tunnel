# Board-neutral packaged-IP integration and RTL elaboration. No PS, pins or DDR.
set script_path [file normalize [info script]]
if {[llength $argv] != 4} {
    error "usage: vivado -mode batch -source $script_path -tclargs <explicit-fpga-part> <packaged-ip-dir> <explicit-test-clock-hz> <new-output-dir>"
}
lassign $argv part ip_root clock_hz output
if {$part eq "" || $ip_root eq ""} { error "part and packaged IP path must be explicit" }
if {[llength [get_parts -quiet $part]] != 1} { error "unknown or ambiguous FPGA part: $part" }
set ip_root [file normalize $ip_root]
if {![file isfile [file join $ip_root component.xml]]} { error "packaged component.xml is absent: $ip_root" }
if {![string is integer -strict $clock_hz] || $clock_hz <= 0} { error "test clock Hz must be a positive integer" }
if {$output eq ""} { error "output path must be explicit" }
set output [file normalize $output]
if {[file exists $output]} {
    if {![file isdirectory $output]} { error "output is not a directory: $output" }
    foreach entry [glob -nocomplain -tails -directory $output * .*] {
        if {$entry ni {. ..}} { error "output directory must be empty; refusing to overwrite $output" }
    }
}
file mkdir $output
create_project tunnel_media_bd_check [file join $output project] -part $part
set_property target_language Verilog [current_project]
set_property ip_repo_paths [list $ip_root] [current_project]
update_ip_catalog
create_bd_design tunnel_media_bd
set target [create_bd_cell -type ip -vlnv quanta.local:tunnel:tunnel_media_axi:1.0 tunnel_media_0]
set axi [create_bd_intf_port -mode Slave -vlnv xilinx.com:interface:aximm_rtl:1.0 s_axi]
set_property -dict [list CONFIG.PROTOCOL AXI4LITE CONFIG.ADDR_WIDTH 12 CONFIG.DATA_WIDTH 32 \
    CONFIG.READ_WRITE_MODE READ_WRITE CONFIG.FREQ_HZ $clock_hz] $axi
set clock [create_bd_port -dir I -type clk -freq_hz $clock_hz clk]
set_property -dict [list CONFIG.FREQ_HZ $clock_hz CONFIG.ASSOCIATED_BUSIF s_axi \
    CONFIG.ASSOCIATED_RESET aresetn] $clock
set reset [create_bd_port -dir I -type rst aresetn]
set_property CONFIG.POLARITY ACTIVE_LOW $reset
connect_bd_intf_net $axi [get_bd_intf_pins $target/s_axi]
connect_bd_net $clock [get_bd_pins $target/clk]
connect_bd_net $reset [get_bd_pins $target/aresetn]
set segments [get_bd_addr_segs $target/s_axi/*]
if {[llength $segments] != 1} { error "expected one AXI register segment" }
# This is a local validation aperture, not a PS physical address assignment.
assign_bd_address -offset 0 -range 4096 -target_address_space [get_bd_addr_spaces s_axi] $segments
validate_bd_design
save_bd_design
set bd_file [get_files */tunnel_media_bd.bd]
set_property generate_synth_checkpoint false $bd_file
generate_target all $bd_file
add_files -norecurse [make_wrapper -files $bd_file -top]
set_property top tunnel_media_bd_wrapper [current_fileset]
update_compile_order -fileset sources_1
synth_design -rtl -top tunnel_media_bd_wrapper -part $part
if {[llength [get_cells -quiet -hier -filter {IS_BLACKBOX == 1}]] != 0} { error "packaged BD contains black boxes" }
if {[llength [get_cells -quiet -hier -filter {REF_NAME == tunnel_media_engine}]] != 1} {
    error "expected one elaborated real Tunnel media engine"
}
set evidence [open [file join $output validation.txt] w]
puts $evidence "PASS packaged IP BD validation and real-core RTL elaboration"
puts $evidence "PART=$part"
puts $evidence "COMPONENT=[file join $ip_root component.xml]"
puts $evidence "TEST_CLOCK_HZ=$clock_hz"
puts $evidence "One external AXI4-Lite target, 32-bit data, 12-bit address, local 4096-byte aperture."
puts $evidence "External clk and active-low aresetn; one real engine; no black boxes."
puts $evidence "UNMET: actual board/PS/address/XDC/clock/reset/UIO integration and physical test."
puts $evidence "UNMET: routed timing qualification, bitstream, Ethernet MAC/PHY, PTP and DMA."
close $evidence
puts "PASS packaged-IP BD: [file join $output validation.txt]"
close_project

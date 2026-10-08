# Board-neutral IP packager. No pin, clock frequency, PS address or board is inferred.
set script_path [file normalize [info script]]
source [file join [file dirname $script_path] common.tcl]
lassign [board_setup $argv $script_path] part output board
ipx::package_project -root_dir [file join $output ip] -vendor quanta.local -library tunnel \
    -taxonomy /UserIP -import_files -set_current true
set core [ipx::current_core]
set_property name tunnel_media_axi $core
set_property display_name {Tunnel media PS logic test} $core
set_property description {AXI4-Lite injected-timeline UDP-payload media test adapter. No MAC, PHY, PTP or DMA. ABI 1.0.} $core
set_property version 1.0 $core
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
puts "PASS IP integrity: $bus_name, one 4096-byte register block, associated clk/aresetn"
puts "Packaged IP: [file join $output ip component.xml]"
puts "See IMPLEMENTATION_GATES.txt. Packaging does not establish timing or board readiness."
close_project

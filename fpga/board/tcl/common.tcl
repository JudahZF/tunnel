# Shared setup. Callers must pass a complete FPGA part and a new/empty output directory.
proc board_setup {argv script_path} {
    if {[llength $argv] != 2} {
        error "usage: vivado -mode batch -source $script_path -tclargs <explicit-fpga-part> <output-dir>"
    }
    lassign $argv part output
    if {$part eq "" || $output eq ""} { error "part and output path must be explicit" }
    if {[llength [get_parts -quiet $part]] != 1} { error "unknown or ambiguous FPGA part: $part" }
    set output [file normalize $output]
    if {[file exists $output]} {
        if {![file isdirectory $output]} { error "output is not a directory: $output" }
        foreach entry [glob -nocomplain -tails -directory $output * .*] {
            if {$entry ni {. ..}} { error "output directory must be empty; refusing to overwrite $output" }
        }
    }
    file mkdir $output
    set board [file normalize [file join [file dirname $script_path] ..]]
    set rtl [file normalize [file join $board .. rtl]]
    if {![file exists [file join $rtl tunnel_media_engine.sv]]} { error "real media engine is absent" }
    create_project tunnel_media_board [file join $output project] -part $part
    set_property target_language Verilog [current_project]
    set sources [concat [list [file join $board tunnel_media_axi.sv]] [lsort [glob -directory $rtl *.sv]]]
    add_files -norecurse $sources
    set_property file_type SystemVerilog [get_files *.sv]
    set_property top tunnel_media_axi [current_fileset]
    update_compile_order -fileset sources_1
    set gate [open [file join $output IMPLEMENTATION_GATES.txt] w]
    puts $gate "PART=$part"
    puts $gate "DEFAULTS: C=2 N=3 L=16 rate=96000 ring=16"
    puts $gate "PS-controlled logic test IP only. Injected time and UDP payload bytes."
    puts $gate "UNMET: board selection, PS AXI integration/address aperture, actual clock/reset, UIO device tree."
    puts $gate "UNMET: board XDC, clock constraints, routed implementation, timing closure, bitstream and physical test."
    puts $gate "UNMET: Ethernet/MAC/PHY, PTP discipline, real-time DMA/audio transport."
    close $gate
    return [list $part $output $board]
}

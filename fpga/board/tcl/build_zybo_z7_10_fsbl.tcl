# Generate a new FSBL from the matching Tunnel Zybo hardware handoff.
if {[llength $argv] != 2} { error "expected XSA and new output directory" }
lassign $argv xsa output
set xsa [file normalize $xsa]
set output [file normalize $output]
if {![file isfile $xsa]} { error "Tunnel Zybo XSA is missing" }
if {[file exists $output]} { error "refusing to overwrite FSBL output: $output" }
file mkdir $output
setws $output
platform create -name tunnel_zybo_platform -hw $xsa -proc ps7_cortexa9_0 -os standalone -out $output
platform write
platform generate
set elfs [glob -nocomplain [file join $output tunnel_zybo_platform zynq_fsbl *.elf]]
if {[llength $elfs] != 1} { error "expected one generated Zynq FSBL" }
file copy [lindex $elfs 0] [file join $output tunnel_zybo_z7_10_fsbl.elf]
puts "PASS TUNNEL_ZYBO_FSBL: generated from $xsa"

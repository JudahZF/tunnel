# RGMII 1000 Mb/s timing for tunnel_rgmii_mac on 7-series HR banks.
# Assumed PHY mode: no PHY internal delays (Linux phy-mode "rgmii"). The FPGA
# provides both delays:
#   RX: RXD/RX_CTL change with RXC (edge-aligned, PHY TskewT within +/-0.5 ns
#       including trace mismatch). The BUFIO clock insertion delays the IDDR
#       capture edge into the data eye; IDELAYE2 taps trim it.
#   TX: TXC is forwarded from a 90 degree MMCM output (tunnel_mac
#       TXC_SHIFT_NS=2), so TXD/TX_CTL are centre-aligned at the PHY. The PHY
#       window is RGMII v2.0 TsetupR = TholdR = 1.0 ns.
# Replace these numbers with the selected PHY datasheet and board trace skew.
# Ports: rgmii_rxc, rgmii_rxd[3:0], rgmii_rx_ctl, rgmii_txc, rgmii_txd[3:0],
# rgmii_tx_ctl. The tunnel_rgmii_mac clk must be the 125 MHz MMCM 0 degree
# output that also clocks the TX ODDRs.

set rgmii_rx_skew 0.5
set rgmii_tx_setup 1.0
set rgmii_tx_hold 1.0

# ---- Receive: edge-aligned DDR, same-edge capture ----
create_clock -name rgmii_rxc -period 8.000 [get_ports rgmii_rxc]
create_clock -name rgmii_rxc_launch -period 8.000
set rgmii_rx_ports [get_ports {rgmii_rxd[*] rgmii_rx_ctl}]
set_input_delay -clock rgmii_rxc_launch -max $rgmii_rx_skew $rgmii_rx_ports
set_input_delay -clock rgmii_rxc_launch -min [expr {-$rgmii_rx_skew}] $rgmii_rx_ports
set_input_delay -clock rgmii_rxc_launch -clock_fall -max $rgmii_rx_skew -add_delay $rgmii_rx_ports
set_input_delay -clock rgmii_rxc_launch -clock_fall -min [expr {-$rgmii_rx_skew}] -add_delay $rgmii_rx_ports
# Each nibble is captured by the delayed copy of the edge that launched it.
# Hold is checked against the next nibble, launched by the opposite edge.
set_multicycle_path -setup 0 -rise_from [get_clocks rgmii_rxc_launch] -rise_to [get_clocks rgmii_rxc]
set_multicycle_path -setup 0 -fall_from [get_clocks rgmii_rxc_launch] -fall_to [get_clocks rgmii_rxc]
set_false_path -setup -rise_from [get_clocks rgmii_rxc_launch] -fall_to [get_clocks rgmii_rxc]
set_false_path -setup -fall_from [get_clocks rgmii_rxc_launch] -rise_to [get_clocks rgmii_rxc]
set_false_path -hold -rise_from [get_clocks rgmii_rxc_launch] -rise_to [get_clocks rgmii_rxc]
set_false_path -hold -fall_from [get_clocks rgmii_rxc_launch] -fall_to [get_clocks rgmii_rxc]

# ---- Transmit: forwarded TXC, centre-aligned DDR output ----
set rgmii_txc_source [get_pins -hierarchical -filter {NAME =~ */tx_io/forward/C}]
create_generated_clock -name rgmii_txc -source $rgmii_txc_source -multiply_by 1 [get_ports rgmii_txc]
set rgmii_tx_ports [get_ports {rgmii_txd[*] rgmii_tx_ctl}]
set_output_delay -clock rgmii_txc -max $rgmii_tx_setup $rgmii_tx_ports
set_output_delay -clock rgmii_txc -min [expr {-$rgmii_tx_hold}] $rgmii_tx_ports
set_output_delay -clock rgmii_txc -clock_fall -max $rgmii_tx_setup -add_delay $rgmii_tx_ports
set_output_delay -clock rgmii_txc -clock_fall -min [expr {-$rgmii_tx_hold}] -add_delay $rgmii_tx_ports
# TXC is 2 ns after the data launch edge. Only the same-polarity TXC edge
# captures each nibble (setup); hold is checked against the next nibble.
set rgmii_sys [get_clocks -of_objects [get_pins -hierarchical -filter {NAME =~ */tx_io/lane[0].launch/C}]]
set_false_path -setup -rise_from $rgmii_sys -fall_to [get_clocks rgmii_txc]
set_false_path -setup -fall_from $rgmii_sys -rise_to [get_clocks rgmii_txc]
set_false_path -hold -rise_from $rgmii_sys -rise_to [get_clocks rgmii_txc]
set_false_path -hold -fall_from $rgmii_sys -fall_to [get_clocks rgmii_txc]

# ---- Clock-domain crossings in tunnel_mac ----
# Gray pointers, the crossing RAM and the RX reset request cross between the
# RX clock and the system clock. The clocks are asynchronous; bound each
# crossing to one period so the two-flop synchronizers keep their margin.
set_max_delay -datapath_only -from [get_clocks rgmii_rxc] -to $rgmii_sys 8.000
set_max_delay -datapath_only -from $rgmii_sys -to [get_clocks rgmii_rxc] 8.000
# The crossing RAM is written on RXC and registered once on the system clock.
# The Gray-pointer protocol keeps an entry stable for two system edges before
# that register samples it, so this is a protocol-safe crossing, not a
# synchronizer. Every other crossing is a two-flop ASYNC_REG synchronizer.
create_waiver -type CDC -id {CDC-1} -user tunnel \
    -from [get_pins -hierarchical -filter {NAME =~ */crossing/memory_reg*/CLK}] \
    -to [get_pins -hierarchical -filter {NAME =~ */crossing/rdata_reg*/D}] \
    -description "Gray-coded FIFO data: stable for two read clocks before it is registered"
create_waiver -type CDC -id {CDC-15} -user tunnel \
    -from [get_pins -hierarchical -filter {NAME =~ */crossing/memory_reg*/CLK}] \
    -to [get_pins -hierarchical -filter {NAME =~ */crossing/rdata_reg*/D}] \
    -description "Gray-coded FIFO data: the read enable comes from the synchronized write pointer"

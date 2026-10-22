# RGMII 1000 Mb/s timing for one tunnel_rgmii_mac port on 7-series HR banks.
# Source this file (non-project flow, or as an unmanaged Tcl constraint file
# in project mode), then call, for each port:
#   tunnel_rgmii_constraints PREFIX MAC_INSTANCE RX_SHIFT_NS TX_MODE
#     PREFIX       port prefix, e.g. rgmii_a (ports PREFIX_rxc, PREFIX_rxd[*] ...)
#     MAC_INSTANCE hierarchical tunnel_rgmii_mac instance, e.g. port_a/mac
#     RX_SHIFT_NS  PHY RX clock delay: 0 = aligned (DP83867 RGMII_RX_CLK_DELAY=0),
#                  else the RGMIIDCTL RX delay (0.25 .. 4.00 ns)
#     TX_MODE      aligned: PHY TX delay off, FPGA TXC 90 degrees (TXC_SHIFT_NS=2)
#                  shifted: PHY TX delay on, FPGA TXC edge-aligned (TXC_SHIFT_NS=0)
# PHY numbers: TI DP83867IR data sheet SNLS484J (June 2026), section 6.9
# "RGMII Timing":
#   TskewT  -0.5 .. +0.5 ns  data to clock at the transmitter, no internal delay
#   TskewR   1.0 .. 2.6 ns   data to clock at the receiver, no internal delay
#   TsetupT, TholdT >= 1.2 ns at the transmitter with internal delay (2.0 ns)
# RX with a PHY delay d: data change at -d +/- 0.8 ns from the RXC edge. 0.8 ns
# is the TsetupT/TholdT guarantee at the default 2.0 ns (2.0 - 1.2); applying
# it to other RGMIIDCTL values is an assumption, not a data-sheet number.
# Without the PHY delay the window is TskewT, +/-0.5 ns.
# Board trace skew is not included; add it to the numbers below.

proc tunnel_rgmii_constraints {prefix mac rx_shift tx_mode} {
    # ---- Receive: same-edge capture by the delayed RXC ----
    # Input delays hold the +/-0.5 ns PHY output skew; tunnel_rgmii_rx_delay
    # adds the PHY RX delay as launch-clock latency and the extra tolerance.
    set rxc ${prefix}_rxc
    set launch ${prefix}_rxc_launch
    create_clock -name $rxc -period 8.000 [get_ports $rxc]
    create_clock -name $launch -period 8.000
    set ports [get_ports [list ${prefix}_rxd[*] ${prefix}_rx_ctl]]
    set_input_delay -clock $launch -max 0.5 $ports
    set_input_delay -clock $launch -min -0.5 $ports
    set_input_delay -clock $launch -clock_fall -max 0.5 -add_delay $ports
    set_input_delay -clock $launch -clock_fall -min -0.5 -add_delay $ports
    tunnel_rgmii_rx_delay $prefix $rx_shift
    # Each nibble is captured by the same RXC edge that the PHY sent it with;
    # hold is checked against the next nibble, sent with the opposite edge.
    set_multicycle_path -setup 0 -rise_from [get_clocks $launch] -rise_to [get_clocks $rxc]
    set_multicycle_path -setup 0 -fall_from [get_clocks $launch] -fall_to [get_clocks $rxc]
    set_false_path -setup -rise_from [get_clocks $launch] -fall_to [get_clocks $rxc]
    set_false_path -setup -fall_from [get_clocks $launch] -rise_to [get_clocks $rxc]
    set_false_path -hold -rise_from [get_clocks $launch] -rise_to [get_clocks $rxc]
    set_false_path -hold -fall_from [get_clocks $launch] -fall_to [get_clocks $rxc]

    # ---- Transmit: ODDR-forwarded TXC ----
    set txc ${prefix}_txc
    create_generated_clock -name $txc -source [get_pins $mac/tx_io/forward/C] -multiply_by 1 [get_ports $txc]
    set sys [get_clocks -of_objects [get_pins $mac/tx_io/lane[0].launch/C]]
    set ports [get_ports [list ${prefix}_txd[*] ${prefix}_tx_ctl]]
    if {$tx_mode eq "aligned"} {
        # TXC is 2 ns after the data. The PHY needs TXC 1.0 .. 2.6 ns after a
        # data change (TskewR): setup 1.0 ns, hold 4.0 - 2.6 = 1.4 ns.
        set_output_delay -clock $txc -max 1.0 $ports
        set_output_delay -clock $txc -min -1.4 $ports
        set_output_delay -clock $txc -clock_fall -max 1.0 -add_delay $ports
        set_output_delay -clock $txc -clock_fall -min -1.4 -add_delay $ports
        set_false_path -setup -rise_from $sys -fall_to [get_clocks $txc]
        set_false_path -setup -fall_from $sys -rise_to [get_clocks $txc]
        set_false_path -hold -rise_from $sys -rise_to [get_clocks $txc]
        set_false_path -hold -fall_from $sys -fall_to [get_clocks $txc]
    } elseif {$tx_mode eq "shifted"} {
        # TXC is edge-aligned; data must change within +/-0.5 ns of each TXC
        # edge at the FPGA pins (TskewT). Setup uses the opposite edge.
        set_output_delay -clock $txc -max 3.5 $ports
        set_output_delay -clock $txc -min 0.5 $ports
        set_output_delay -clock $txc -clock_fall -max 3.5 -add_delay $ports
        set_output_delay -clock $txc -clock_fall -min 0.5 -add_delay $ports
        set_false_path -setup -rise_from $sys -rise_to [get_clocks $txc]
        set_false_path -setup -fall_from $sys -fall_to [get_clocks $txc]
        set_false_path -hold -rise_from $sys -fall_to [get_clocks $txc]
        set_false_path -hold -fall_from $sys -rise_to [get_clocks $txc]
    } else {
        error "TX_MODE must be aligned or shifted"
    }

    # ---- Clock-domain crossings in tunnel_mac ----
    # Gray pointers, the crossing RAM and the RX reset request. Bound each to
    # one period so the two-flop synchronizers keep their margin.
    set_max_delay -datapath_only -from [get_clocks $rxc] -to $sys 8.000
    set_max_delay -datapath_only -from $sys -to [get_clocks $rxc] 8.000
    # The crossing RAM is written on RXC and registered once on the system
    # clock; the Gray protocol keeps the entry stable for two system edges.
    foreach id {CDC-1 CDC-15} {
        create_waiver -type CDC -id $id -user tunnel \
            -from [get_pins -hierarchical -filter "NAME =~ $mac/mac/crossing/memory_reg*/CLK"] \
            -to [get_pins -hierarchical -filter "NAME =~ $mac/mac/crossing/rdata_reg*/D"] \
            -description "Gray-coded FIFO data: stable for two read clocks before it is registered"
    }
}

# PHY RX delay d: data leave the PHY d before the RXC edge. Settable again
# after routing (post-route sweeps). A shifted PHY gets +/-0.3 ns more on top
# of the +/-0.5 ns skew (the 1.2 ns TsetupT/TholdT guarantee at 2.0 ns).
proc tunnel_rgmii_rx_delay {prefix rx_shift} {
    set launch [get_clocks ${prefix}_rxc_launch]
    set_clock_latency -source [expr {-$rx_shift}] $launch
    set_clock_uncertainty -from $launch -to [get_clocks ${prefix}_rxc] [expr {$rx_shift == 0 ? 0.0 : 0.3}]
}

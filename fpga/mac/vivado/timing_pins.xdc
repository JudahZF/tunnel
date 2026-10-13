# Example pin map for the timing harness only: xc7z020clg400, HR bank 35.
# Qubit 2 pins are not chosen yet. Keep RXC on a clock-capable pin and its
# RXD/RX_CTL in the same bank (BUFIO reach) and clock region (BUFR reach).
set_property PACKAGE_PIN K17 [get_ports clk125_in]       ;# IO_L12P_T1_MRCC_35
set_property PACKAGE_PIN H16 [get_ports rgmii_rxc]       ;# IO_L13P_T2_MRCC_35
set_property PACKAGE_PIN G17 [get_ports {rgmii_rxd[0]}]  ;# IO_L16P_T2_35
set_property PACKAGE_PIN G18 [get_ports {rgmii_rxd[1]}]  ;# IO_L16N_T2_35
set_property PACKAGE_PIN J20 [get_ports {rgmii_rxd[2]}]  ;# IO_L17P_T2_35
set_property PACKAGE_PIN H20 [get_ports {rgmii_rxd[3]}]  ;# IO_L17N_T2_35
set_property PACKAGE_PIN G19 [get_ports rgmii_rx_ctl]    ;# IO_L18P_T2_35
set_property PACKAGE_PIN K14 [get_ports rgmii_txc]       ;# IO_L20P_T3_35
set_property PACKAGE_PIN J14 [get_ports {rgmii_txd[0]}]  ;# IO_L20N_T3_35
set_property PACKAGE_PIN L14 [get_ports {rgmii_txd[1]}]  ;# IO_L22P_T3_35
set_property PACKAGE_PIN L15 [get_ports {rgmii_txd[2]}]  ;# IO_L22N_T3_35
set_property PACKAGE_PIN M14 [get_ports {rgmii_txd[3]}]  ;# IO_L23P_T3_35
set_property PACKAGE_PIN M15 [get_ports rgmii_tx_ctl]    ;# IO_L23N_T3_35
set_property PACKAGE_PIN N15 [get_ports rst_in]          ;# IO_L21P_T3_35
set_property PACKAGE_PIN N16 [get_ports probe]           ;# IO_L21N_T3_35
# RGMII v2.0 signalling is 2.5 V; bank 35 VCCO = 2.5 V is an assumption.
set_property IOSTANDARD LVCMOS25 [get_ports -filter {NAME =~ rgmii_* || NAME == clk125_in || NAME == rst_in || NAME == probe}]
set_property SLEW FAST [get_ports {rgmii_txc rgmii_txd[*] rgmii_tx_ctl}]
set_property DRIVE 12 [get_ports {rgmii_txc rgmii_txd[*] rgmii_tx_ctl}]
create_clock -name clk125_in -period 8.000 [get_ports clk125_in]
# Board requirement (README "125 MHz clock"): at most 100 ps peak-to-peak
# period jitter at this pin. Timing includes it.
set_input_jitter [get_clocks clk125_in] 0.100
# Harness-only pins: no board timing.
set_false_path -from [get_ports rst_in]
set_false_path -to [get_ports probe]

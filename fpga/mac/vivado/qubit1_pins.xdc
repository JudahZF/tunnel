# Qubit 1 PL pins (XC7Z020-CLG400 plan) for the MAC timing harness. Source:
# qubit/hardware/qubit2/reports/io/pl_pins.csv, which qubit/hardware/qubit1/README.md
# adopts. Data A: bank 35, data B: bank 34, both banks at VCCO 1.8 V. Qubit 1 has
# only data A; the harness routes both. Only RGMII and the 25 MHz reference are used here.
# Qubit 2 is an XC7Z030-FBG484 with other pins (qubit/shell/qubit2).
# Copy the values again if the board plan changes.
set_property -dict {PACKAGE_PIN N18  IOSTANDARD LVCMOS18} [get_ports {clk_25m}] ;# IO_L13P_T2_MRCC_34, bank 34
set_property -dict {PACKAGE_PIN L19  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_rx_ctl}] ;# IO_L9P_T1_DQS_AD3P_35, bank 35
set_property -dict {PACKAGE_PIN K17  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_rxc}] ;# IO_L12P_T1_MRCC_35, bank 35
set_property -dict {PACKAGE_PIN M19  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_rxd[0]}] ;# IO_L7P_T1_AD2P_35, bank 35
set_property -dict {PACKAGE_PIN M20  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_rxd[1]}] ;# IO_L7N_T1_AD2N_35, bank 35
set_property -dict {PACKAGE_PIN M17  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_rxd[2]}] ;# IO_L8P_T1_AD10P_35, bank 35
set_property -dict {PACKAGE_PIN M18  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_rxd[3]}] ;# IO_L8N_T1_AD10N_35, bank 35
set_property -dict {PACKAGE_PIN D20  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_tx_ctl}] ;# IO_L4N_T0_35, bank 35
set_property -dict {PACKAGE_PIN C20  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_txc}] ;# IO_L1P_T0_AD0P_35, bank 35
set_property -dict {PACKAGE_PIN B20  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_txd[0]}] ;# IO_L1N_T0_AD0N_35, bank 35
set_property -dict {PACKAGE_PIN B19  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_txd[1]}] ;# IO_L2P_T0_AD8P_35, bank 35
set_property -dict {PACKAGE_PIN A20  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_txd[2]}] ;# IO_L2N_T0_AD8N_35, bank 35
set_property -dict {PACKAGE_PIN D19  IOSTANDARD LVCMOS18} [get_ports {rgmii_a_txd[3]}] ;# IO_L4P_T0_35, bank 35
set_property -dict {PACKAGE_PIN T16  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_rx_ctl}] ;# IO_L9P_T1_DQS_34, bank 34
set_property -dict {PACKAGE_PIN U18  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_rxc}] ;# IO_L12P_T1_MRCC_34, bank 34
set_property -dict {PACKAGE_PIN Y16  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_rxd[0]}] ;# IO_L7P_T1_34, bank 34
set_property -dict {PACKAGE_PIN Y17  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_rxd[1]}] ;# IO_L7N_T1_34, bank 34
set_property -dict {PACKAGE_PIN W14  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_rxd[2]}] ;# IO_L8P_T1_34, bank 34
set_property -dict {PACKAGE_PIN Y14  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_rxd[3]}] ;# IO_L8N_T1_34, bank 34
set_property -dict {PACKAGE_PIN W13  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_tx_ctl}] ;# IO_L4N_T0_34, bank 34
set_property -dict {PACKAGE_PIN T11  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_txc}] ;# IO_L1P_T0_34, bank 34
set_property -dict {PACKAGE_PIN T10  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_txd[0]}] ;# IO_L1N_T0_34, bank 34
set_property -dict {PACKAGE_PIN T12  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_txd[1]}] ;# IO_L2P_T0_34, bank 34
set_property -dict {PACKAGE_PIN U12  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_txd[2]}] ;# IO_L2N_T0_34, bank 34
set_property -dict {PACKAGE_PIN V12  IOSTANDARD LVCMOS18} [get_ports {rgmii_b_txd[3]}] ;# IO_L4P_T0_34, bank 34
set_property -dict {SLEW FAST DRIVE 8} [get_ports {rgmii_?_txc rgmii_?_txd[*] rgmii_?_tx_ctl}]
# Harness-only pins (unused by the board plan): no board timing.
set_property -dict {PACKAGE_PIN G14 IOSTANDARD LVCMOS18} [get_ports rst_in] ;# IO_0_35
set_property -dict {PACKAGE_PIN J15 IOSTANDARD LVCMOS18} [get_ports probe]  ;# IO_25_35
set_false_path -from [get_ports rst_in]
set_false_path -to [get_ports probe]
# 25 MHz reference (SiT8208 + LMK1C1104 in the board plan). 100 ps peak-to-peak
# period jitter is this README's board limit; the board stream used 50 ps.
create_clock -name clk_25m -period 40.000 [get_ports clk_25m]
set_input_jitter [get_clocks clk_25m] 0.100

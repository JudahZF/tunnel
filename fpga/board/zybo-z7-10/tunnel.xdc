# PHY reset is PS EMIO GPIO54, as in the confirmed Zybo preset.
set_property PACKAGE_PIN E17 [get_ports eth_rst_b]
set_property IOSTANDARD LVCMOS33 [get_ports eth_rst_b]
# Software holds the reset level; it is not a synchronous sample output.
set_false_path -to [get_ports eth_rst_b]

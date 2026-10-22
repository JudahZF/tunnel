// Co-simulation top: the PS-facing blocks of one Qubit 2 data port.
// tunnel_rgmii_mac (Qubit 2 settings: TXC_SHIFT_NS=0, txc_clk = clk), its
// tunnel_mac_frame_port on the PS streams, and tunnel_mdio with two PHY
// reset outputs. One AXI4-Lite port: address [13:12] selects 0 MAC,
// 1 frame port, 2 MDIO (the bench keeps each address stable through its
// transaction). The media lane is idle.
module tunnel_mac_ps_test #(
    parameter integer TS_DEPTH = 4
) (
    input wire clk, rst,
    input wire rgmii_rxc,
    input wire [3:0] rgmii_rxd,
    input wire rgmii_rx_ctl,
    output wire rgmii_txc,
    output wire [3:0] rgmii_txd,
    output wire rgmii_tx_ctl,
    input wire [47:0] ptp_seconds,
    input wire [31:0] ptp_nanoseconds, ptp_fraction, ptp_epoch,
    input wire [79:0] ptp_now_ns,
    input wire ptp_time_valid, ptp_flush,
    input wire [63:0] ptp_timeline,
    input wire [13:0] s_axi_awaddr,
    input wire s_axi_awvalid,
    output wire s_axi_awready,
    input wire [31:0] s_axi_wdata,
    input wire [3:0] s_axi_wstrb,
    input wire s_axi_wvalid,
    output wire s_axi_wready,
    output wire [1:0] s_axi_bresp,
    output wire s_axi_bvalid,
    input wire s_axi_bready,
    input wire [13:0] s_axi_araddr,
    input wire s_axi_arvalid,
    output wire s_axi_arready,
    output wire [31:0] s_axi_rdata,
    output wire [1:0] s_axi_rresp,
    output wire s_axi_rvalid,
    input wire s_axi_rready,
    output wire port_irq,
    output wire mdc, mdio_o, mdio_t,
    input wire mdio_i,
    output wire [1:0] phy_reset_n,
    input wire [1:0] phy_int_n
);
    wire [1:0] wsel = s_axi_awaddr[13:12], rsel = s_axi_araddr[13:12];
    wire [2:0] awready, wready, bvalid, arready, rvalid;
    wire [1:0] bresp [0:2];
    wire [1:0] rresp [0:2];
    wire [31:0] rdata [0:2];
    assign s_axi_awready = wsel < 3 && awready[wsel];
    assign s_axi_wready = wsel < 3 && wready[wsel];
    assign s_axi_bvalid = wsel < 3 && bvalid[wsel];
    assign s_axi_bresp = wsel < 3 ? bresp[wsel] : 2'b11;
    assign s_axi_arready = rsel < 3 && arready[rsel];
    assign s_axi_rvalid = rsel < 3 && rvalid[rsel];
    assign s_axi_rresp = rsel < 3 ? rresp[rsel] : 2'b11;
    assign s_axi_rdata = rsel < 3 ? rdata[rsel] : 32'd0;
    wire [2:0] awvalid = {wsel == 2, wsel == 1, wsel == 0} & {3{s_axi_awvalid}};
    wire [2:0] wvalid = {wsel == 2, wsel == 1, wsel == 0} & {3{s_axi_wvalid}};
    wire [2:0] bready = {wsel == 2, wsel == 1, wsel == 0} & {3{s_axi_bready}};
    wire [2:0] arvalid = {rsel == 2, rsel == 1, rsel == 0} & {3{s_axi_arvalid}};
    wire [2:0] rready = {rsel == 2, rsel == 1, rsel == 0} & {3{s_axi_rready}};

    wire rx_tvalid, rx_tready, rx_tlast, tx_tvalid, tx_tready, tx_tlast, mac_irq;
    wire [7:0] rx_tdata, tx_tdata;
    /* verilator lint_off UNUSEDSIGNAL */
    wire media_rx_valid, media_rx_last, media_rx_frame_ok, media_rx_path, media_tx_ready;
    wire [7:0] media_rx_data;
    wire [79:0] media_rx_arrival_ns;
    wire [31:0] media_rx_packet_id;
    /* verilator lint_on UNUSEDSIGNAL */

    tunnel_rgmii_mac #(.TS_DEPTH(TS_DEPTH), .TXC_SHIFT_NS(0), .USE_IDELAY(1)) mac (
        .clk(clk), .txc_clk(clk), .rst(rst),
        .rgmii_rxc(rgmii_rxc), .rgmii_rxd(rgmii_rxd), .rgmii_rx_ctl(rgmii_rx_ctl),
        .rgmii_txc(rgmii_txc), .rgmii_txd(rgmii_txd), .rgmii_tx_ctl(rgmii_tx_ctl),
        .ptp_seconds(ptp_seconds), .ptp_nanoseconds(ptp_nanoseconds), .ptp_fraction(ptp_fraction),
        .ptp_epoch(ptp_epoch), .ptp_now_ns(ptp_now_ns), .ptp_time_valid(ptp_time_valid),
        .ptp_flush(ptp_flush), .ptp_timeline(ptp_timeline),
        .s_axi_awaddr(s_axi_awaddr[11:0]), .s_axi_awvalid(awvalid[0]), .s_axi_awready(awready[0]),
        .s_axi_wdata(s_axi_wdata), .s_axi_wstrb(s_axi_wstrb), .s_axi_wvalid(wvalid[0]),
        .s_axi_wready(wready[0]), .s_axi_bresp(bresp[0]), .s_axi_bvalid(bvalid[0]),
        .s_axi_bready(bready[0]), .s_axi_araddr(s_axi_araddr[11:0]), .s_axi_arvalid(arvalid[0]),
        .s_axi_arready(arready[0]), .s_axi_rdata(rdata[0]), .s_axi_rresp(rresp[0]),
        .s_axi_rvalid(rvalid[0]), .s_axi_rready(rready[0]),
        .m_axis_rx_tvalid(rx_tvalid), .m_axis_rx_tready(rx_tready),
        .m_axis_rx_tdata(rx_tdata), .m_axis_rx_tlast(rx_tlast),
        .s_axis_tx_tvalid(tx_tvalid), .s_axis_tx_tready(tx_tready),
        .s_axis_tx_tdata(tx_tdata), .s_axis_tx_tlast(tx_tlast),
        .media_rx_valid(media_rx_valid), .media_rx_ready(1'b1),
        .media_rx_data(media_rx_data), .media_rx_last(media_rx_last),
        .media_rx_frame_ok(media_rx_frame_ok), .media_rx_path(media_rx_path),
        .media_rx_arrival_ns(media_rx_arrival_ns), .media_rx_packet_id(media_rx_packet_id),
        .media_tx_valid(1'b0), .media_tx_ready(media_tx_ready),
        .media_tx_data(8'd0), .media_tx_last(1'b0), .media_tx_abort(1'b0),
        .irq(mac_irq)
    );

    tunnel_mac_frame_port port (
        .clk(clk), .rst(rst),
        .s_axi_awaddr(s_axi_awaddr[11:0]), .s_axi_awvalid(awvalid[1]), .s_axi_awready(awready[1]),
        .s_axi_wdata(s_axi_wdata), .s_axi_wstrb(s_axi_wstrb), .s_axi_wvalid(wvalid[1]),
        .s_axi_wready(wready[1]), .s_axi_bresp(bresp[1]), .s_axi_bvalid(bvalid[1]),
        .s_axi_bready(bready[1]), .s_axi_araddr(s_axi_araddr[11:0]), .s_axi_arvalid(arvalid[1]),
        .s_axi_arready(arready[1]), .s_axi_rdata(rdata[1]), .s_axi_rresp(rresp[1]),
        .s_axi_rvalid(rvalid[1]), .s_axi_rready(rready[1]),
        .s_axis_rx_tvalid(rx_tvalid), .s_axis_rx_tready(rx_tready),
        .s_axis_rx_tdata(rx_tdata), .s_axis_rx_tlast(rx_tlast),
        .m_axis_tx_tvalid(tx_tvalid), .m_axis_tx_tready(tx_tready),
        .m_axis_tx_tdata(tx_tdata), .m_axis_tx_tlast(tx_tlast),
        .mac_irq(mac_irq), .irq(port_irq)
    );

    tunnel_mdio #(.CLK_HZ(125000000), .PHYS(2)) mdio (
        .clk(clk), .rst(rst),
        .s_axi_awaddr(s_axi_awaddr[11:0]), .s_axi_awvalid(awvalid[2]), .s_axi_awready(awready[2]),
        .s_axi_wdata(s_axi_wdata), .s_axi_wstrb(s_axi_wstrb), .s_axi_wvalid(wvalid[2]),
        .s_axi_wready(wready[2]), .s_axi_bresp(bresp[2]), .s_axi_bvalid(bvalid[2]),
        .s_axi_bready(bready[2]), .s_axi_araddr(s_axi_araddr[11:0]), .s_axi_arvalid(arvalid[2]),
        .s_axi_arready(arready[2]), .s_axi_rdata(rdata[2]), .s_axi_rresp(rresp[2]),
        .s_axi_rvalid(rvalid[2]), .s_axi_rready(rready[2]),
        .mdc(mdc), .mdio_o(mdio_o), .mdio_t(mdio_t), .mdio_i(mdio_i),
        .phy_reset_n(phy_reset_n), .phy_int_n(phy_int_n)
    );
endmodule

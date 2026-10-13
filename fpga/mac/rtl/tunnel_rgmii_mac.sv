// RGMII 1000 Mb/s MAC with PTP timestamps: tunnel_rgmii_rx + tunnel_mac +
// tunnel_rgmii_tx. clk is the 125 MHz transmit/system clock; txc_clk drives
// the forwarded TXC (see tunnel_rgmii_tx). Ports other than RGMII match
// tunnel_mac; see ../INTERFACE.md.
module tunnel_rgmii_mac #(
    parameter integer TS_DEPTH = 16,
    parameter integer PS_RX_BYTES = 4096,
    parameter integer PS_TX_BYTES = 4096,
    parameter integer TXC_SHIFT_NS = 2,
    parameter integer USE_IDELAY = 1,
    parameter integer RXC_DELAY_TAPS = 6,
    parameter integer RXD_DELAY_TAPS = 0,
    parameter IODELAY_GROUP = "tunnel_rgmii"
) (
    input wire clk, txc_clk, rst,
    input wire rgmii_rxc,
    input wire [3:0] rgmii_rxd,
    input wire rgmii_rx_ctl,
    output wire rgmii_txc,
    output wire [3:0] rgmii_txd,
    output wire rgmii_tx_ctl,

    // PTP timeline from tunnel_disciplined_clock (pre-edge reading convention).
    input wire [47:0] ptp_seconds,
    input wire [31:0] ptp_nanoseconds, ptp_fraction, ptp_epoch,
    input wire [79:0] ptp_now_ns,
    input wire ptp_time_valid, ptp_flush,
    input wire [63:0] ptp_timeline,

    input wire [11:0] s_axi_awaddr,
    input wire s_axi_awvalid,
    output wire s_axi_awready,
    input wire [31:0] s_axi_wdata,
    input wire [3:0] s_axi_wstrb,
    input wire s_axi_wvalid,
    output wire s_axi_wready,
    output wire [1:0] s_axi_bresp,
    output wire s_axi_bvalid,
    input wire s_axi_bready,
    input wire [11:0] s_axi_araddr,
    input wire s_axi_arvalid,
    output wire s_axi_arready,
    output wire [31:0] s_axi_rdata,
    output wire [1:0] s_axi_rresp,
    output wire s_axi_rvalid,
    input wire s_axi_rready,

    output wire m_axis_rx_tvalid,
    input wire m_axis_rx_tready,
    output wire [7:0] m_axis_rx_tdata,
    output wire m_axis_rx_tlast,
    input wire s_axis_tx_tvalid,
    output wire s_axis_tx_tready,
    input wire [7:0] s_axis_tx_tdata,
    input wire s_axis_tx_tlast,

    // To tunnel_net_rx mac_* inputs.
    output wire media_rx_valid,
    input wire media_rx_ready,
    output wire [7:0] media_rx_data,
    output wire media_rx_last, media_rx_frame_ok, media_rx_path,
    output wire [79:0] media_rx_arrival_ns,
    output wire [31:0] media_rx_packet_id,
    // From tunnel_net_tx mac_* outputs.
    input wire media_tx_valid,
    output wire media_tx_ready,
    input wire [7:0] media_tx_data,
    input wire media_tx_last, media_tx_abort,

    output wire irq
);
    wire rx_clk, gmii_rx_dv, gmii_rx_er, gmii_tx_en, gmii_tx_er;
    wire [7:0] gmii_rxd, gmii_txd;
    tunnel_rgmii_rx #(.USE_IDELAY(USE_IDELAY), .RXC_DELAY_TAPS(RXC_DELAY_TAPS),
                     .RXD_DELAY_TAPS(RXD_DELAY_TAPS), .IODELAY_GROUP(IODELAY_GROUP)) rx_io (
        .rgmii_rxc(rgmii_rxc), .rgmii_rxd(rgmii_rxd), .rgmii_rx_ctl(rgmii_rx_ctl),
        .rx_clk(rx_clk), .gmii_rxd(gmii_rxd), .gmii_rx_dv(gmii_rx_dv), .gmii_rx_er(gmii_rx_er)
    );
    tunnel_rgmii_tx tx_io (
        .clk(clk), .txc_clk(txc_clk), .gmii_txd(gmii_txd), .gmii_tx_en(gmii_tx_en),
        .gmii_tx_er(gmii_tx_er), .rgmii_txc(rgmii_txc), .rgmii_txd(rgmii_txd), .rgmii_tx_ctl(rgmii_tx_ctl)
    );
    tunnel_mac #(.TS_DEPTH(TS_DEPTH), .PS_RX_BYTES(PS_RX_BYTES), .PS_TX_BYTES(PS_TX_BYTES),
                 .TXC_SHIFT_NS(TXC_SHIFT_NS)) mac (
        .clk(clk), .rst(rst), .rx_clk(rx_clk), .gmii_rxd(gmii_rxd), .gmii_rx_dv(gmii_rx_dv),
        .gmii_rx_er(gmii_rx_er), .gmii_txd(gmii_txd), .gmii_tx_en(gmii_tx_en), .gmii_tx_er(gmii_tx_er),
        .ptp_seconds(ptp_seconds),
        .ptp_nanoseconds(ptp_nanoseconds),
        .ptp_fraction(ptp_fraction),
        .ptp_epoch(ptp_epoch),
        .ptp_now_ns(ptp_now_ns),
        .ptp_time_valid(ptp_time_valid),
        .ptp_flush(ptp_flush),
        .ptp_timeline(ptp_timeline),
        .s_axi_awaddr(s_axi_awaddr),
        .s_axi_awvalid(s_axi_awvalid),
        .s_axi_awready(s_axi_awready),
        .s_axi_wdata(s_axi_wdata),
        .s_axi_wstrb(s_axi_wstrb),
        .s_axi_wvalid(s_axi_wvalid),
        .s_axi_wready(s_axi_wready),
        .s_axi_bresp(s_axi_bresp),
        .s_axi_bvalid(s_axi_bvalid),
        .s_axi_bready(s_axi_bready),
        .s_axi_araddr(s_axi_araddr),
        .s_axi_arvalid(s_axi_arvalid),
        .s_axi_arready(s_axi_arready),
        .s_axi_rdata(s_axi_rdata),
        .s_axi_rresp(s_axi_rresp),
        .s_axi_rvalid(s_axi_rvalid),
        .s_axi_rready(s_axi_rready),
        .m_axis_rx_tvalid(m_axis_rx_tvalid),
        .m_axis_rx_tready(m_axis_rx_tready),
        .m_axis_rx_tdata(m_axis_rx_tdata),
        .m_axis_rx_tlast(m_axis_rx_tlast),
        .s_axis_tx_tvalid(s_axis_tx_tvalid),
        .s_axis_tx_tready(s_axis_tx_tready),
        .s_axis_tx_tdata(s_axis_tx_tdata),
        .s_axis_tx_tlast(s_axis_tx_tlast),
        .media_rx_valid(media_rx_valid),
        .media_rx_ready(media_rx_ready),
        .media_rx_data(media_rx_data),
        .media_rx_last(media_rx_last),
        .media_rx_frame_ok(media_rx_frame_ok),
        .media_rx_path(media_rx_path),
        .media_rx_arrival_ns(media_rx_arrival_ns),
        .media_rx_packet_id(media_rx_packet_id),
        .media_tx_valid(media_tx_valid),
        .media_tx_ready(media_tx_ready),
        .media_tx_data(media_tx_data),
        .media_tx_last(media_tx_last),
        .media_tx_abort(media_tx_abort),
        .irq(irq)
    );
endmodule

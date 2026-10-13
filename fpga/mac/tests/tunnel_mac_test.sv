// Test top: the RGMII MAC with the unmodified tunnel_net_rx and tunnel_net_tx.
// Media loop: MAC RX media lane -> tunnel_net_rx -> UDP payload ->
// tunnel_net_tx -> MAC TX media input. Configuration ports pass through.
module tunnel_mac_test #(
    parameter integer TS_DEPTH = 4,
    parameter integer TXC_SHIFT_NS = 2
) (
    input wire clk, txc_clk, rst,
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
    output wire irq,
    // tunnel_net_rx configuration and observation.
    input wire rxcfg_valid,
    output wire rxcfg_ready, rxcfg_error,
    input wire [47:0] rxcfg_local_mac,
    input wire [31:0] rxcfg_local_ip,
    input wire [15:0] rxcfg_media_port,
    output wire payload_valid, payload_ready, payload_last,
    output wire [79:0] payload_arrival_ns,
    output wire [31:0] payload_packet_id,
    output wire [31:0] net_rx_accepted, net_rx_rejected,
    output wire net_rx_reject_valid,
    output wire [3:0] net_rx_reject_reason,
    // tunnel_net_tx configuration.
    input wire txcfg_valid,
    output wire txcfg_ready, txcfg_error,
    input wire [47:0] txcfg_src_mac, txcfg_dst_mac,
    input wire [31:0] txcfg_src_ip, txcfg_dst_ip,
    input wire [15:0] txcfg_src_port, txcfg_dst_port,
    input wire tx_clock_step,
    output wire [31:0] net_tx_sent
);
    wire media_rx_valid, media_rx_ready, media_rx_last, media_rx_frame_ok, media_rx_path;
    wire [7:0] media_rx_data;
    wire [79:0] media_rx_arrival_ns;
    wire [31:0] media_rx_packet_id;
    wire media_tx_valid, media_tx_ready, media_tx_last, media_tx_abort;
    wire [7:0] media_tx_data;

    tunnel_rgmii_mac #(.TS_DEPTH(TS_DEPTH), .TXC_SHIFT_NS(TXC_SHIFT_NS), .USE_IDELAY(1)) dut (
        .clk(clk), .txc_clk(txc_clk), .rst(rst),
        .rgmii_rxc(rgmii_rxc), .rgmii_rxd(rgmii_rxd), .rgmii_rx_ctl(rgmii_rx_ctl),
        .rgmii_txc(rgmii_txc), .rgmii_txd(rgmii_txd), .rgmii_tx_ctl(rgmii_tx_ctl),
        .ptp_seconds(ptp_seconds), .ptp_nanoseconds(ptp_nanoseconds), .ptp_fraction(ptp_fraction),
        .ptp_epoch(ptp_epoch), .ptp_now_ns(ptp_now_ns), .ptp_time_valid(ptp_time_valid),
        .ptp_flush(ptp_flush), .ptp_timeline(ptp_timeline),
        .s_axi_awaddr(s_axi_awaddr), .s_axi_awvalid(s_axi_awvalid), .s_axi_awready(s_axi_awready),
        .s_axi_wdata(s_axi_wdata), .s_axi_wstrb(s_axi_wstrb), .s_axi_wvalid(s_axi_wvalid),
        .s_axi_wready(s_axi_wready), .s_axi_bresp(s_axi_bresp), .s_axi_bvalid(s_axi_bvalid),
        .s_axi_bready(s_axi_bready), .s_axi_araddr(s_axi_araddr), .s_axi_arvalid(s_axi_arvalid),
        .s_axi_arready(s_axi_arready), .s_axi_rdata(s_axi_rdata), .s_axi_rresp(s_axi_rresp),
        .s_axi_rvalid(s_axi_rvalid), .s_axi_rready(s_axi_rready),
        .m_axis_rx_tvalid(m_axis_rx_tvalid), .m_axis_rx_tready(m_axis_rx_tready),
        .m_axis_rx_tdata(m_axis_rx_tdata), .m_axis_rx_tlast(m_axis_rx_tlast),
        .s_axis_tx_tvalid(s_axis_tx_tvalid), .s_axis_tx_tready(s_axis_tx_tready),
        .s_axis_tx_tdata(s_axis_tx_tdata), .s_axis_tx_tlast(s_axis_tx_tlast),
        .media_rx_valid(media_rx_valid), .media_rx_ready(media_rx_ready),
        .media_rx_data(media_rx_data), .media_rx_last(media_rx_last),
        .media_rx_frame_ok(media_rx_frame_ok), .media_rx_path(media_rx_path),
        .media_rx_arrival_ns(media_rx_arrival_ns), .media_rx_packet_id(media_rx_packet_id),
        .media_tx_valid(media_tx_valid), .media_tx_ready(media_tx_ready),
        .media_tx_data(media_tx_data), .media_tx_last(media_tx_last), .media_tx_abort(media_tx_abort),
        .irq(irq)
    );

    wire [7:0] payload_data;
    wire payload_empty;
    /* verilator lint_off UNUSEDSIGNAL */
    wire payload_frame_ok, payload_path;
    wire [5:0] payload_dscp;
    wire [31:0] net_rx_overflow, net_rx_reject_id, net_tx_accepted, net_tx_rejected, net_tx_reject_id;
    wire net_tx_reject_valid, mac_tx_path;
    wire [2:0] net_tx_reject_reason;
    wire [31:0] mac_tx_packet_id, mac_tx_epoch;
    wire [79:0] mac_tx_time;
    wire [10:0] mac_tx_length;
    /* verilator lint_on UNUSEDSIGNAL */
    tunnel_net_rx #(.PACKET_SLOTS(4)) net_rx (
        .clk(clk), .rst(rst), .cfg_valid(rxcfg_valid), .cfg_ready(rxcfg_ready), .cfg_error(rxcfg_error),
        .cfg_local_mac(rxcfg_local_mac), .cfg_local_ip(rxcfg_local_ip), .cfg_media_port(rxcfg_media_port),
        .cfg_unicast(1'b1), .cfg_multicast(1'b0), .cfg_group_ip(32'd0),
        .cfg_untagged(1'b1), .cfg_tagged(1'b0), .cfg_vlan_id(12'd0),
        .mac_valid(media_rx_valid), .mac_ready(media_rx_ready), .mac_data(media_rx_data),
        .mac_last(media_rx_last), .mac_frame_ok(media_rx_frame_ok), .mac_abort(1'b0),
        .mac_path(media_rx_path), .mac_arrival_ns(media_rx_arrival_ns), .mac_packet_id(media_rx_packet_id),
        .rx_valid(payload_valid), .rx_ready(payload_ready), .rx_data(payload_data),
        .rx_last(payload_last), .rx_frame_ok(payload_frame_ok), .rx_empty(payload_empty),
        .rx_path(payload_path), .rx_arrival_ns(payload_arrival_ns), .rx_packet_id(payload_packet_id),
        .rx_dscp(payload_dscp), .accepted_count(net_rx_accepted), .rejected_count(net_rx_rejected),
        .overflow_count(net_rx_overflow), .reject_valid(net_rx_reject_valid),
        .reject_reason(net_rx_reject_reason), .reject_packet_id(net_rx_reject_id)
    );
    tunnel_net_tx #(.PACKET_SLOTS(4)) net_tx (
        .clk(clk), .rst(rst), .clock_step(tx_clock_step),
        .cfg_valid(txcfg_valid), .cfg_ready(txcfg_ready), .cfg_error(txcfg_error),
        .cfg_src_mac(txcfg_src_mac), .cfg_dst_mac(txcfg_dst_mac),
        .cfg_src_ip(txcfg_src_ip), .cfg_dst_ip(txcfg_dst_ip),
        .cfg_src_port(txcfg_src_port), .cfg_dst_port(txcfg_dst_port), .cfg_dscp(6'd34),
        .cfg_multicast(1'b0), .cfg_resolved(1'b1), .cfg_udp_zero(1'b0), .cfg_tagged(1'b0),
        .cfg_vlan_tci(16'd0), .cfg_path(1'b0), .cfg_epoch(32'd0),
        .tx_valid(payload_valid), .tx_ready(payload_ready), .tx_data(payload_data),
        .tx_last(payload_last), .tx_empty(payload_empty), .tx_abort(1'b0),
        .tx_packet_id(payload_packet_id), .tx_time_ns(payload_arrival_ns),
        .mac_valid(media_tx_valid), .mac_ready(media_tx_ready), .mac_data(media_tx_data),
        .mac_last(media_tx_last), .mac_abort(media_tx_abort), .mac_path(mac_tx_path),
        .mac_packet_id(mac_tx_packet_id), .mac_epoch(mac_tx_epoch), .mac_time_ns(mac_tx_time),
        .mac_frame_length(mac_tx_length), .accepted_count(net_tx_accepted),
        .rejected_count(net_tx_rejected), .sent_count(net_tx_sent),
        .reject_valid(net_tx_reject_valid), .reject_reason(net_tx_reject_reason),
        .reject_packet_id(net_tx_reject_id)
    );
endmodule

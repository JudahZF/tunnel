// Timing harness only, not a product image. Two RGMII MACs on the Qubit 1
// CLG400 plan's PL pins (data A bank 35, data B bank 34, LVCMOS18) and the
// 25 MHz reference on its MRCC pin. One MMCM: x40 (VCO 1000 MHz), /8 for the
// 125 MHz system clock, /8 at 90 degrees for TXC when the PHY TX delay is off
// (with the PHY TX delay on, TXC uses the system clock), /5 for the 200 MHz
// IDELAYCTRL reference.
// tunnel_disciplined_clock (REF_HZ=125000000) on the same clock drives the
// PTP time inputs of both MACs; its own event queues are unused. Registers
// that a 64-bit LFSR fills drive every other input, and all outputs fold
// into one registered probe pin. These registers stand for the PS bridge and
// the network adapters.
module tunnel_mac_timing_top #(
    parameter integer TXC_SHIFT_NS = 2, // 2: PHY TX delay off (90 degree TXC); 0: PHY TX delay on
    parameter integer RXC_DELAY_TAPS = 6,
    parameter integer RXD_DELAY_TAPS = 0
) (
    input wire clk_25m, rst_in,
    input wire rgmii_a_rxc, rgmii_b_rxc,
    input wire [3:0] rgmii_a_rxd, rgmii_b_rxd,
    input wire rgmii_a_rx_ctl, rgmii_b_rx_ctl,
    output wire rgmii_a_txc, rgmii_b_txc,
    output wire [3:0] rgmii_a_txd, rgmii_b_txd,
    output wire rgmii_a_tx_ctl, rgmii_b_tx_ctl,
    output reg probe
);
    generate
        if (TXC_SHIFT_NS != 0 && TXC_SHIFT_NS != 2) begin : bad_parameters
            TUNNEL_MAC_HARNESS_UNSUPPORTED_TXC_SHIFT invalid_parameters();
        end
    endgenerate
    wire feedback, feedback_buffered, clk0_raw, txc_raw, clk200_raw, locked;
    wire clk, txc_clk, clk200;
    MMCME2_BASE #(
        .CLKIN1_PERIOD(40.0), .DIVCLK_DIVIDE(1), .CLKFBOUT_MULT_F(40.0),
        .CLKOUT0_DIVIDE_F(8.0), .CLKOUT0_PHASE(0.0),
        .CLKOUT1_DIVIDE(8), .CLKOUT1_PHASE(TXC_SHIFT_NS == 2 ? 90.0 : 0.0),
        .CLKOUT2_DIVIDE(5), .CLKOUT2_PHASE(0.0)
    ) clocks (
        .CLKIN1(clk_25m), .CLKFBIN(feedback_buffered), .CLKFBOUT(feedback), .CLKFBOUTB(),
        .CLKOUT0(clk0_raw), .CLKOUT0B(), .CLKOUT1(txc_raw), .CLKOUT1B(),
        .CLKOUT2(clk200_raw), .CLKOUT2B(), .CLKOUT3(), .CLKOUT3B(), .CLKOUT4(), .CLKOUT5(),
        .CLKOUT6(), .LOCKED(locked), .PWRDWN(1'b0), .RST(rst_in)
    );
    BUFG feedback_buffer (.I(feedback), .O(feedback_buffered));
    BUFG clk_buffer (.I(clk0_raw), .O(clk));
    // With the PHY TX delay on, TXC must be edge-aligned with the data, so the
    // TXC ODDR uses the data clock itself (shared BUFG, no MMCM output skew).
    if (TXC_SHIFT_NS == 2) begin : txc_90
        BUFG txc_buffer (.I(txc_raw), .O(txc_clk));
    end else begin : txc_0
        assign txc_clk = clk;
    end
    BUFG ref_buffer (.I(clk200_raw), .O(clk200));

    (* ASYNC_REG = "TRUE" *) reg [2:0] reset_sync = 3'b111;
    always @(posedge clk or negedge locked) begin
        if (!locked) reset_sync <= 3'b111;
        else reset_sync <= {reset_sync[1:0], 1'b0};
    end
    reg rst = 1'b1;
    always @(posedge clk) rst <= reset_sync[2];

    // One IDELAYCTRL per bank: the two ports sit in different clock regions.
    (* IODELAY_GROUP = "tunnel_rgmii_a" *)
    IDELAYCTRL delay_control_a (.REFCLK(clk200), .RST(!locked), .RDY());
    (* IODELAY_GROUP = "tunnel_rgmii_b" *)
    IDELAYCTRL delay_control_b (.REFCLK(clk200), .RST(!locked), .RDY());

    localparam integer STIM_BITS = 832;
    reg [63:0] lfsr = 64'h0123456789abcdef;
    reg [STIM_BITS-1:0] stim = 0;
    always @(posedge clk) begin
        lfsr <= {lfsr[62:0], lfsr[63] ^ lfsr[62] ^ lfsr[60] ^ lfsr[59]};
        stim <= {stim[STIM_BITS-65:0], lfsr};
    end

    // PTP time source shared by both ports.
    wire [47:0] seconds, snapshot_seconds;
    wire [31:0] nanoseconds, fraction, epoch, snapshot_nanoseconds, snapshot_fraction, snapshot_epoch;
    wire [79:0] now_ns;
    wire [63:0] timeline, media_time, increment_q32, snapshot_media, snapshot_timeline;
    wire signed [63:0] frequency_ppt, snapshot_frequency_ppt;
    wire time_valid, timestamp_flush, cmd_ready, cmd_rsp_valid, sample_edge, clock_step, media_valid;
    wire initialized, time_overflow, media_overflow, rate_96k, snapshot_req_ready, snapshot_valid;
    wire snapshot_time_valid, snapshot_media_valid;
    wire [3:0] cmd_rsp_error;
    wire [2:0] clock_state, snapshot_state;
    tunnel_disciplined_clock #(.REF_HZ(125000000), .EVENT_DEPTH(1)) ptp_clock (
        .clk(clk), .rst(rst),
        .cmd_valid(stim[600] & stim[601] & stim[602]), .cmd_ready(cmd_ready), .cmd_op(stim[605:603]),
        .cmd_seconds({16'd0, stim[653:606]}), .cmd_nanoseconds(stim[685:654]),
        .cmd_delta_ns({{64{stim[749]}}, stim[749:686]}), .cmd_frequency_ppt({{34{stim[779]}}, stim[779:750]}),
        .cmd_epoch(stim[811:780]), .cmd_rate_96k(stim[812]), .cmd_time_valid(stim[813]),
        .cmd_state(stim[816:814]), .cmd_rsp_valid(cmd_rsp_valid), .cmd_rsp_ready(stim[817]),
        .cmd_rsp_error(cmd_rsp_error),
        .seconds(seconds), .nanoseconds(nanoseconds), .fraction(fraction), .now_ns(now_ns),
        .media_time(media_time), .sample_edge(sample_edge), .clock_step(clock_step),
        .timestamp_flush(timestamp_flush), .time_valid(time_valid), .media_valid(media_valid),
        .initialized(initialized), .time_overflow(time_overflow), .media_overflow(media_overflow),
        .rate_96k(rate_96k), .clock_state(clock_state), .epoch(epoch), .timeline(timeline),
        .frequency_ppt(frequency_ppt), .increment_q32(increment_q32),
        .snapshot_req_valid(stim[818]), .snapshot_req_ready(snapshot_req_ready),
        .snapshot_valid(snapshot_valid), .snapshot_ready(stim[819]),
        .snapshot_seconds(snapshot_seconds), .snapshot_nanoseconds(snapshot_nanoseconds),
        .snapshot_fraction(snapshot_fraction), .snapshot_media(snapshot_media),
        .snapshot_timeline(snapshot_timeline), .snapshot_epoch(snapshot_epoch),
        .snapshot_state(snapshot_state), .snapshot_time_valid(snapshot_time_valid),
        .snapshot_media_valid(snapshot_media_valid), .snapshot_frequency_ppt(snapshot_frequency_ppt),
        .rx_event_valid(1'b0), .rx_event_dropped(1'b0), .rx_event_ready(), .rx_event_identity(80'd0),
        .rx_event_path(1'b0), .rx_event_type(4'd0), .rx_event_sequence(16'd0), .rx_event_cookie(64'd0),
        .rx_timestamp_valid(), .rx_timestamp_ready(1'b0), .rx_timestamp_data(), .rx_queue_level(),
        .rx_overflow_count(), .rx_flushed_count(), .rx_overflow(),
        .tx_event_valid(1'b0), .tx_event_dropped(1'b0), .tx_event_ready(), .tx_event_identity(80'd0),
        .tx_event_path(1'b0), .tx_event_type(4'd0), .tx_event_sequence(16'd0), .tx_event_cookie(64'd0),
        .tx_timestamp_valid(), .tx_timestamp_ready(1'b0), .tx_timestamp_data(), .tx_queue_level(),
        .tx_overflow_count(), .tx_flushed_count(), .tx_overflow()
    );
    wire [575:0] clock_observed = {cmd_ready, cmd_rsp_valid, cmd_rsp_error, sample_edge, clock_step,
        media_valid, initialized, time_overflow, media_overflow, rate_96k, clock_state, media_time,
        increment_q32, frequency_ppt, snapshot_req_ready, snapshot_valid, snapshot_seconds,
        snapshot_nanoseconds, snapshot_fraction, snapshot_media, snapshot_timeline, snapshot_epoch,
        snapshot_state, snapshot_time_valid, snapshot_media_valid, snapshot_frequency_ppt, 25'd0};

    // Two ports with separate stimulus slices; outputs fold into the probe.
    wire [355:0] port_observed;
    tunnel_mac_harness_port #(.TXC_SHIFT_NS(TXC_SHIFT_NS), .RXC_DELAY_TAPS(RXC_DELAY_TAPS),
        .RXD_DELAY_TAPS(RXD_DELAY_TAPS), .IODELAY_GROUP("tunnel_rgmii_a")) port_a (
        .clk(clk), .txc_clk(txc_clk), .rst(rst), .stim(stim[87:0]),
        .seconds(seconds), .nanoseconds(nanoseconds), .fraction(fraction), .epoch(epoch),
        .now_ns(now_ns), .time_valid(time_valid), .timestamp_flush(timestamp_flush), .timeline(timeline),
        .rgmii_rxc(rgmii_a_rxc), .rgmii_rxd(rgmii_a_rxd), .rgmii_rx_ctl(rgmii_a_rx_ctl),
        .rgmii_txc(rgmii_a_txc), .rgmii_txd(rgmii_a_txd), .rgmii_tx_ctl(rgmii_a_tx_ctl),
        .observed(port_observed[177:0])
    );
    tunnel_mac_harness_port #(.TXC_SHIFT_NS(TXC_SHIFT_NS), .RXC_DELAY_TAPS(RXC_DELAY_TAPS),
        .RXD_DELAY_TAPS(RXD_DELAY_TAPS), .IODELAY_GROUP("tunnel_rgmii_b")) port_b (
        .clk(clk), .txc_clk(txc_clk), .rst(rst), .stim(stim[387:300]),
        .seconds(seconds), .nanoseconds(nanoseconds), .fraction(fraction), .epoch(epoch),
        .now_ns(now_ns), .time_valid(time_valid), .timestamp_flush(timestamp_flush), .timeline(timeline),
        .rgmii_rxc(rgmii_b_rxc), .rgmii_rxd(rgmii_b_rxd), .rgmii_rx_ctl(rgmii_b_rx_ctl),
        .rgmii_txc(rgmii_b_txc), .rgmii_txd(rgmii_b_txd), .rgmii_tx_ctl(rgmii_b_tx_ctl),
        .observed(port_observed[355:178])
    );

    wire [931:0] observed = {clock_observed, port_observed};
    reg [931:0] observed_q = 0;
    always @(posedge clk) begin
        observed_q <= observed;
        probe <= ^observed_q;
    end
endmodule

// One harness port: a tunnel_rgmii_mac with register-driven non-RGMII inputs.
module tunnel_mac_harness_port #(
    parameter integer TXC_SHIFT_NS = 2,
    parameter integer RXC_DELAY_TAPS = 6,
    parameter integer RXD_DELAY_TAPS = 0,
    parameter IODELAY_GROUP = "tunnel_rgmii"
) (
    input wire clk, txc_clk, rst,
    input wire [87:0] stim,
    input wire [47:0] seconds,
    input wire [31:0] nanoseconds, fraction, epoch,
    input wire [79:0] now_ns,
    input wire time_valid, timestamp_flush,
    input wire [63:0] timeline,
    input wire rgmii_rxc,
    input wire [3:0] rgmii_rxd,
    input wire rgmii_rx_ctl,
    output wire rgmii_txc,
    output wire [3:0] rgmii_txd,
    output wire rgmii_tx_ctl,
    output wire [177:0] observed
);
    wire s_axi_awready, s_axi_wready, s_axi_bvalid, s_axi_arready, s_axi_rvalid;
    wire [1:0] s_axi_bresp, s_axi_rresp;
    wire [31:0] s_axi_rdata;
    wire m_axis_rx_tvalid, m_axis_rx_tlast, s_axis_tx_tready;
    wire [7:0] m_axis_rx_tdata;
    wire media_rx_valid, media_rx_last, media_rx_frame_ok, media_rx_path, media_tx_ready, irq;
    wire [7:0] media_rx_data;
    wire [79:0] media_rx_arrival_ns;
    wire [31:0] media_rx_packet_id;
    tunnel_rgmii_mac #(.TXC_SHIFT_NS(TXC_SHIFT_NS), .USE_IDELAY(1), .RXC_DELAY_TAPS(RXC_DELAY_TAPS),
                       .RXD_DELAY_TAPS(RXD_DELAY_TAPS), .IODELAY_GROUP(IODELAY_GROUP)) mac (
        .clk(clk), .txc_clk(txc_clk), .rst(rst),
        .rgmii_rxc(rgmii_rxc), .rgmii_rxd(rgmii_rxd), .rgmii_rx_ctl(rgmii_rx_ctl),
        .rgmii_txc(rgmii_txc), .rgmii_txd(rgmii_txd), .rgmii_tx_ctl(rgmii_tx_ctl),
        .ptp_seconds(seconds), .ptp_nanoseconds(nanoseconds), .ptp_fraction(fraction),
        .ptp_epoch(epoch), .ptp_now_ns(now_ns), .ptp_time_valid(time_valid),
        .ptp_flush(timestamp_flush), .ptp_timeline(timeline),
        .s_axi_awaddr(stim[11:0]), .s_axi_awvalid(stim[12]), .s_axi_awready(s_axi_awready),
        .s_axi_wdata(stim[44:13]), .s_axi_wstrb(stim[48:45]), .s_axi_wvalid(stim[49]),
        .s_axi_wready(s_axi_wready), .s_axi_bresp(s_axi_bresp), .s_axi_bvalid(s_axi_bvalid),
        .s_axi_bready(stim[50]), .s_axi_araddr(stim[62:51]), .s_axi_arvalid(stim[63]),
        .s_axi_arready(s_axi_arready), .s_axi_rdata(s_axi_rdata), .s_axi_rresp(s_axi_rresp),
        .s_axi_rvalid(s_axi_rvalid), .s_axi_rready(stim[64]),
        .m_axis_rx_tvalid(m_axis_rx_tvalid), .m_axis_rx_tready(stim[65]),
        .m_axis_rx_tdata(m_axis_rx_tdata), .m_axis_rx_tlast(m_axis_rx_tlast),
        .s_axis_tx_tvalid(stim[66]), .s_axis_tx_tready(s_axis_tx_tready),
        .s_axis_tx_tdata(stim[74:67]), .s_axis_tx_tlast(stim[75]),
        .media_rx_valid(media_rx_valid), .media_rx_ready(stim[76]),
        .media_rx_data(media_rx_data), .media_rx_last(media_rx_last),
        .media_rx_frame_ok(media_rx_frame_ok), .media_rx_path(media_rx_path),
        .media_rx_arrival_ns(media_rx_arrival_ns), .media_rx_packet_id(media_rx_packet_id),
        .media_tx_valid(stim[77]), .media_tx_ready(media_tx_ready),
        .media_tx_data(stim[85:78]), .media_tx_last(stim[86]), .media_tx_abort(stim[87]),
        .irq(irq)
    );
    assign observed = {s_axi_awready, s_axi_wready, s_axi_bvalid, s_axi_arready, s_axi_rvalid,
        s_axi_bresp, s_axi_rresp, s_axi_rdata, m_axis_rx_tvalid, m_axis_rx_tlast,
        s_axis_tx_tready, m_axis_rx_tdata, media_rx_valid, media_rx_last, media_rx_frame_ok,
        media_rx_path, media_tx_ready, irq, media_rx_data, media_rx_arrival_ns, media_rx_packet_id};
endmodule

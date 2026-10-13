// Timing harness only, not a product image. Real RGMII and clock pins on HR
// bank 35 of xc7z020clg400; an MMCM makes 125 MHz (0 and 90 degrees) and the
// 200 MHz IDELAYCTRL reference from a 125 MHz input (for example the PHY
// CLK125 output). tunnel_disciplined_clock runs on the same 125 MHz clock
// (REF_HZ=125000000) and drives the MAC PTP time inputs, as in one-domain
// integration; its event queues are unused (the MAC has its own). Registers
// that a 64-bit LFSR fills drive every other input of both blocks, and all
// outputs fold into one registered probe pin. These registers stand for the
// PS bridge and the network adapters.
module tunnel_mac_timing_top #(
    parameter integer RXC_DELAY_TAPS = 6,
    parameter integer RXD_DELAY_TAPS = 0
) (
    input wire clk125_in, rst_in,
    input wire rgmii_rxc,
    input wire [3:0] rgmii_rxd,
    input wire rgmii_rx_ctl,
    output wire rgmii_txc,
    output wire [3:0] rgmii_txd,
    output wire rgmii_tx_ctl,
    output reg probe
);
    wire feedback, feedback_buffered, clk0_raw, clk90_raw, clk200_raw, locked;
    wire clk, txc_clk, clk200;
    MMCME2_BASE #(
        .CLKIN1_PERIOD(8.0), .DIVCLK_DIVIDE(1), .CLKFBOUT_MULT_F(8.0),
        .CLKOUT0_DIVIDE_F(8.0), .CLKOUT0_PHASE(0.0),
        .CLKOUT1_DIVIDE(8), .CLKOUT1_PHASE(90.0),
        .CLKOUT2_DIVIDE(5), .CLKOUT2_PHASE(0.0)
    ) clocks (
        .CLKIN1(clk125_in), .CLKFBIN(feedback_buffered), .CLKFBOUT(feedback), .CLKFBOUTB(),
        .CLKOUT0(clk0_raw), .CLKOUT0B(), .CLKOUT1(clk90_raw), .CLKOUT1B(),
        .CLKOUT2(clk200_raw), .CLKOUT2B(), .CLKOUT3(), .CLKOUT3B(), .CLKOUT4(), .CLKOUT5(),
        .CLKOUT6(), .LOCKED(locked), .PWRDWN(1'b0), .RST(rst_in)
    );
    BUFG feedback_buffer (.I(feedback), .O(feedback_buffered));
    BUFG clk_buffer (.I(clk0_raw), .O(clk));
    BUFG txc_buffer (.I(clk90_raw), .O(txc_clk));
    BUFG ref_buffer (.I(clk200_raw), .O(clk200));

    (* ASYNC_REG = "TRUE" *) reg [2:0] reset_sync = 3'b111;
    always @(posedge clk or negedge locked) begin
        if (!locked) reset_sync <= 3'b111;
        else reset_sync <= {reset_sync[1:0], 1'b0};
    end
    reg rst = 1'b1;
    always @(posedge clk) rst <= reset_sync[2];

    (* IODELAY_GROUP = "tunnel_rgmii" *)
    IDELAYCTRL delay_control (.REFCLK(clk200), .RST(!locked), .RDY());

    // LFSR-filled stimulus registers for every non-RGMII MAC input.
    localparam integer STIM_BITS = 768;
    reg [63:0] lfsr = 64'h0123456789abcdef;
    reg [STIM_BITS-1:0] stim = 0;
    always @(posedge clk) begin
        lfsr <= {lfsr[62:0], lfsr[63] ^ lfsr[62] ^ lfsr[60] ^ lfsr[59]};
        stim <= {stim[STIM_BITS-65:0], lfsr};
    end

    // PTP time source in the MAC clock domain. Command fields come from
    // stim[767:380]; cmd_valid needs three stim bits so most cycles idle.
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
        .cmd_valid(stim[380] & stim[381] & stim[382]), .cmd_ready(cmd_ready), .cmd_op(stim[385:383]),
        .cmd_seconds({16'd0, stim[433:386]}), .cmd_nanoseconds(stim[465:434]),
        .cmd_delta_ns({{64{stim[529]}}, stim[529:466]}), .cmd_frequency_ppt({{34{stim[559]}}, stim[559:530]}),
        .cmd_epoch(stim[591:560]), .cmd_rate_96k(stim[592]), .cmd_time_valid(stim[593]),
        .cmd_state(stim[596:594]), .cmd_rsp_valid(cmd_rsp_valid), .cmd_rsp_ready(stim[597]),
        .cmd_rsp_error(cmd_rsp_error),
        .seconds(seconds), .nanoseconds(nanoseconds), .fraction(fraction), .now_ns(now_ns),
        .media_time(media_time), .sample_edge(sample_edge), .clock_step(clock_step),
        .timestamp_flush(timestamp_flush), .time_valid(time_valid), .media_valid(media_valid),
        .initialized(initialized), .time_overflow(time_overflow), .media_overflow(media_overflow),
        .rate_96k(rate_96k), .clock_state(clock_state), .epoch(epoch), .timeline(timeline),
        .frequency_ppt(frequency_ppt), .increment_q32(increment_q32),
        .snapshot_req_valid(stim[598]), .snapshot_req_ready(snapshot_req_ready),
        .snapshot_valid(snapshot_valid), .snapshot_ready(stim[599]),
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

    wire s_axi_awready, s_axi_wready, s_axi_bvalid, s_axi_arready, s_axi_rvalid;
    wire [1:0] s_axi_bresp, s_axi_rresp;
    wire [31:0] s_axi_rdata;
    wire m_axis_rx_tvalid, m_axis_rx_tlast, s_axis_tx_tready;
    wire [7:0] m_axis_rx_tdata;
    wire media_rx_valid, media_rx_last, media_rx_frame_ok, media_rx_path, media_tx_ready, irq;
    wire [7:0] media_rx_data;
    wire [79:0] media_rx_arrival_ns;
    wire [31:0] media_rx_packet_id;
    tunnel_rgmii_mac #(.USE_IDELAY(1), .RXC_DELAY_TAPS(RXC_DELAY_TAPS), .RXD_DELAY_TAPS(RXD_DELAY_TAPS)) mac (
        .clk(clk), .txc_clk(txc_clk), .rst(rst),
        .rgmii_rxc(rgmii_rxc), .rgmii_rxd(rgmii_rxd), .rgmii_rx_ctl(rgmii_rx_ctl),
        .rgmii_txc(rgmii_txc), .rgmii_txd(rgmii_txd), .rgmii_tx_ctl(rgmii_tx_ctl),
        .ptp_seconds(seconds), .ptp_nanoseconds(nanoseconds), .ptp_fraction(fraction),
        .ptp_epoch(epoch), .ptp_now_ns(now_ns), .ptp_time_valid(time_valid),
        .ptp_flush(timestamp_flush), .ptp_timeline(timeline),
        .s_axi_awaddr(stim[303:292]), .s_axi_awvalid(stim[304]), .s_axi_awready(s_axi_awready),
        .s_axi_wdata(stim[336:305]), .s_axi_wstrb(stim[340:337]), .s_axi_wvalid(stim[341]),
        .s_axi_wready(s_axi_wready), .s_axi_bresp(s_axi_bresp), .s_axi_bvalid(s_axi_bvalid),
        .s_axi_bready(stim[342]), .s_axi_araddr(stim[354:343]), .s_axi_arvalid(stim[355]),
        .s_axi_arready(s_axi_arready), .s_axi_rdata(s_axi_rdata), .s_axi_rresp(s_axi_rresp),
        .s_axi_rvalid(s_axi_rvalid), .s_axi_rready(stim[356]),
        .m_axis_rx_tvalid(m_axis_rx_tvalid), .m_axis_rx_tready(stim[357]),
        .m_axis_rx_tdata(m_axis_rx_tdata), .m_axis_rx_tlast(m_axis_rx_tlast),
        .s_axis_tx_tvalid(stim[358]), .s_axis_tx_tready(s_axis_tx_tready),
        .s_axis_tx_tdata(stim[366:359]), .s_axis_tx_tlast(stim[367]),
        .media_rx_valid(media_rx_valid), .media_rx_ready(stim[368]),
        .media_rx_data(media_rx_data), .media_rx_last(media_rx_last),
        .media_rx_frame_ok(media_rx_frame_ok), .media_rx_path(media_rx_path),
        .media_rx_arrival_ns(media_rx_arrival_ns), .media_rx_packet_id(media_rx_packet_id),
        .media_tx_valid(stim[369]), .media_tx_ready(media_tx_ready),
        .media_tx_data(stim[377:370]), .media_tx_last(stim[378]), .media_tx_abort(stim[379]),
        .irq(irq)
    );

    wire [753:0] observed = {clock_observed,
        s_axi_awready, s_axi_wready, s_axi_bvalid, s_axi_arready, s_axi_rvalid,
        s_axi_bresp, s_axi_rresp, s_axi_rdata, m_axis_rx_tvalid, m_axis_rx_tlast,
        s_axis_tx_tready, m_axis_rx_tdata, media_rx_valid, media_rx_last, media_rx_frame_ok,
        media_rx_path, media_tx_ready, irq, media_rx_data, media_rx_arrival_ns,
        media_rx_packet_id};
    reg [753:0] observed_q = 0;
    always @(posedge clk) begin
        observed_q <= observed;
        probe <= ^observed_q;
    end
endmodule

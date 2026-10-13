// PS register bridge of the hardware-class PTP clock: tunnel_disciplined_clock
// and tunnel_clock_pps behind one AXI4-Lite slave (4 KiB, ../README.md
// "PS register interface"). The command and snapshot words are those of the
// clockbench ABI 1.0 (../../board/test-shell/rtl/tunnel_clockbench.sv); the
// event-queue actions 5..10 are refused because each MAC keeps its own
// queues. CAPS bit 3 adds the PPS registers at 0x140..0x158.
// One clock; aresetn is active-low and synchronous to clk.
module tunnel_clock_axi #(
    parameter integer REF_HZ = 125000000
) (
    input wire clk, aresetn,
    input wire [11:0] s_axi_awaddr,
    input wire [2:0] s_axi_awprot,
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
    input wire [2:0] s_axi_arprot,
    input wire s_axi_arvalid,
    output wire s_axi_arready,
    output wire [31:0] s_axi_rdata,
    output wire [1:0] s_axi_rresp,
    output wire s_axi_rvalid,
    input wire s_axi_rready,
    // Live clock outputs for the MACs and the media path.
    output wire [47:0] seconds,
    output wire [31:0] nanoseconds, fraction, epoch,
    output wire [79:0] now_ns,
    output wire [63:0] timeline, media_time,
    output wire time_valid, media_valid, initialized, rate_96k,
    output wire timestamp_flush, sample_edge, clock_step,
    output wire [2:0] clock_state,
    // 1 PPS for a test pin.
    output wire pps
);
    localparam [31:0] PPS_WIDTH_RESET = 32'd100000000;
    wire wr_valid;
    wire [9:0] wr_index, rd_index;
    wire [31:0] wr_data;
    wire [3:0] wr_strb;
    reg wr_error, rd_error;
    reg [31:0] rd_data;
    tunnel_test_axil bus (.*);

    reg [31:0] stage [0:11], pending [0:11];
    reg cmd_pending, snapshot_pending, rsp_pop, snap_pop;
    reg [31:0] command_count, flush_count;
    reg pps_enable;
    reg [29:0] pps_width;
    wire cmd_ready, cmd_rsp_valid, snap_ready, snap_valid, snap_time_valid, snap_media_valid;
    wire [3:0] cmd_rsp_error;
    wire [47:0] snap_seconds;
    wire [31:0] snap_ns, snap_fraction, snap_epoch;
    wire [63:0] snap_media, snap_timeline, snap_frequency;
    wire [2:0] snap_state;
    reg [79:0] snap_now;
    wire time_overflow, media_overflow;
    wire [63:0] frequency_ppt, increment_q32;
    wire [31:0] pps_count, pps_ns, pps_fraction;
    wire [47:0] pps_seconds;
    wire [479:0] snapshot_words = {16'd0, snap_now, snap_frequency,
        27'd0, snap_media_valid, snap_time_valid, snap_state, snap_epoch,
        snap_timeline, snap_media, snap_fraction, snap_ns, 16'd0, snap_seconds};
    // The event queues are idle: each MAC keeps its own.
    wire rx_ready, rx_valid, rx_overflow, tx_ready, tx_valid, tx_overflow;
    wire [373:0] rx_data, tx_data;
    wire [31:0] rx_level, rx_overflows, rx_flushed, tx_level, tx_overflows, tx_flushed;
    wire unused = &{1'b0, frequency_ppt, increment_q32,
        rx_ready, rx_valid, rx_overflow, tx_ready, tx_valid, tx_overflow, rx_data, tx_data,
        rx_level, rx_overflows, rx_flushed, tx_level, tx_overflows, tx_flushed};

    tunnel_disciplined_clock #(.REF_HZ(REF_HZ), .EVENT_DEPTH(1)) clock_core (
        .clk(clk), .rst(!aresetn), .cmd_valid(cmd_pending), .cmd_ready(cmd_ready),
        .cmd_op(pending[0][2:0]), .cmd_seconds({pending[2], pending[1]}), .cmd_nanoseconds(pending[3]),
        .cmd_delta_ns({pending[7], pending[6], pending[5], pending[4]}),
        .cmd_frequency_ppt({pending[9], pending[8]}), .cmd_epoch(pending[10]),
        .cmd_rate_96k(pending[11][4]), .cmd_time_valid(pending[11][3]), .cmd_state(pending[11][2:0]),
        .cmd_rsp_valid(cmd_rsp_valid), .cmd_rsp_ready(rsp_pop), .cmd_rsp_error(cmd_rsp_error),
        .seconds(seconds), .nanoseconds(nanoseconds), .fraction(fraction), .now_ns(now_ns),
        .media_time(media_time), .sample_edge(sample_edge), .clock_step(clock_step),
        .timestamp_flush(timestamp_flush), .time_valid(time_valid), .media_valid(media_valid),
        .initialized(initialized), .time_overflow(time_overflow), .media_overflow(media_overflow),
        .rate_96k(rate_96k), .clock_state(clock_state), .epoch(epoch), .timeline(timeline),
        .frequency_ppt(frequency_ppt), .increment_q32(increment_q32),
        .snapshot_req_valid(snapshot_pending), .snapshot_req_ready(snap_ready), .snapshot_valid(snap_valid),
        .snapshot_ready(snap_pop || timestamp_flush),
        .snapshot_seconds(snap_seconds), .snapshot_nanoseconds(snap_ns), .snapshot_fraction(snap_fraction),
        .snapshot_media(snap_media), .snapshot_timeline(snap_timeline), .snapshot_epoch(snap_epoch),
        .snapshot_state(snap_state), .snapshot_time_valid(snap_time_valid),
        .snapshot_media_valid(snap_media_valid), .snapshot_frequency_ppt(snap_frequency),
        .rx_event_valid(1'b0), .rx_event_ready(rx_ready), .rx_event_dropped(1'b0), .rx_event_identity(80'd0),
        .rx_event_path(1'b0), .rx_event_type(4'd0), .rx_event_sequence(16'd0), .rx_event_cookie(64'd0),
        .rx_timestamp_valid(rx_valid), .rx_timestamp_ready(1'b0), .rx_timestamp_data(rx_data),
        .rx_queue_level(rx_level), .rx_overflow_count(rx_overflows), .rx_flushed_count(rx_flushed),
        .rx_overflow(rx_overflow),
        .tx_event_valid(1'b0), .tx_event_ready(tx_ready), .tx_event_dropped(1'b0), .tx_event_identity(80'd0),
        .tx_event_path(1'b0), .tx_event_type(4'd0), .tx_event_sequence(16'd0), .tx_event_cookie(64'd0),
        .tx_timestamp_valid(tx_valid), .tx_timestamp_ready(1'b0), .tx_timestamp_data(tx_data),
        .tx_queue_level(tx_level), .tx_overflow_count(tx_overflows), .tx_flushed_count(tx_flushed),
        .tx_overflow(tx_overflow)
    );

    tunnel_clock_pps pulse (
        .clk(clk), .rst(!aresetn), .enable(pps_enable), .width_ns(pps_width),
        .seconds(seconds), .nanoseconds(nanoseconds), .fraction(fraction),
        .time_valid(time_valid), .clock_step(clock_step), .pps(pps),
        .edge_count(pps_count), .edge_seconds(pps_seconds),
        .edge_nanoseconds(pps_ns), .edge_fraction(pps_fraction)
    );

    always @* begin
        wr_error = 0;
        if (wr_index >= 10'h020 && wr_index < 10'h02c) begin end
        else if (wr_index == 10'h010) begin
            if (wr_strb != 4'hf || timestamp_flush) wr_error = 1;
            case (wr_data)
                1: if (cmd_pending || cmd_rsp_valid || stage[0] > 3 || stage[11][31:5] != 0) wr_error = 1;
                2: if (!cmd_rsp_valid) wr_error = 1;
                3: if (snapshot_pending || snap_valid || cmd_pending) wr_error = 1;
                4: if (!snap_valid) wr_error = 1;
                default: wr_error = 1;
            endcase
        end else if (wr_index == 10'h050) begin
            if (wr_strb != 4'hf || wr_data[31:1] != 0) wr_error = 1;
        end else if (wr_index == 10'h051) begin
            if (wr_strb != 4'hf || wr_data == 0 || wr_data > 32'd999999999) wr_error = 1;
        end else wr_error = 1;
        rd_data = 0;
        rd_error = 0;
        case (rd_index)
            10'h000: rd_data = 32'h54434b31;
            10'h001: rd_data = 32'h00010000;
            10'h002: rd_data = 32'h0000000b;
            10'h003: rd_data = REF_HZ;
            10'h004: rd_data = {16'd0, clock_state, rate_96k, 2'b00, media_overflow, time_overflow,
                media_valid, time_valid, initialized, 2'b00,
                (snap_valid && !timestamp_flush), cmd_rsp_valid, cmd_pending};
            10'h005: rd_data = {28'd0, cmd_rsp_error};
            10'h006: rd_data = command_count;
            10'h007: rd_data = flush_count;
            10'h050: rd_data = {31'd0, pps_enable};
            10'h051: rd_data = {2'd0, pps_width};
            10'h052: rd_data = pps_count;
            10'h053: rd_data = pps_seconds[31:0];
            10'h054: rd_data = {16'd0, pps_seconds[47:32]};
            10'h055: rd_data = pps_ns;
            10'h056: rd_data = pps_fraction;
            default: begin
                if (rd_index >= 10'h020 && rd_index < 10'h02c) rd_data = stage[rd_index[3:0]];
                else if (rd_index >= 10'h040 && rd_index < 10'h04f) begin
                    rd_error = !snap_valid || timestamp_flush;
                    rd_data = snapshot_words[32 * (rd_index - 10'h040) +: 32];
                end else rd_error = 1;
            end
        endcase
    end

    integer i, b;
    always @(posedge clk) begin
        if (!aresetn) begin
            cmd_pending <= 0; snapshot_pending <= 0; rsp_pop <= 0; snap_pop <= 0;
            command_count <= 0; flush_count <= 0; snap_now <= 0;
            pps_enable <= 0; pps_width <= PPS_WIDTH_RESET[29:0];
            for (i = 0; i < 12; i = i + 1) begin stage[i] <= 0; pending[i] <= 0; end
        end else begin
            rsp_pop <= 0; snap_pop <= 0;
            if (cmd_pending && cmd_ready) begin cmd_pending <= 0; command_count <= command_count + 1'b1; end
            if (snapshot_pending && snap_ready) begin snapshot_pending <= 0; snap_now <= now_ns; end
            if (wr_valid && !wr_error) begin
                if (wr_index >= 10'h020 && wr_index < 10'h02c)
                    for (b = 0; b < 4; b = b + 1) if (wr_strb[b]) stage[wr_index[3:0]][b*8 +: 8] <= wr_data[b*8 +: 8];
                if (wr_index == 10'h010) case (wr_data)
                    1: begin cmd_pending <= 1; for (i = 0; i < 12; i = i + 1) pending[i] <= stage[i]; end
                    2: rsp_pop <= 1;
                    3: snapshot_pending <= 1;
                    4: snap_pop <= 1;
                    default: begin end
                endcase
                if (wr_index == 10'h050) pps_enable <= wr_data[0];
                if (wr_index == 10'h051) pps_width <= wr_data[29:0];
            end
            if (timestamp_flush) begin
                snapshot_pending <= 0;
                flush_count <= flush_count + 1'b1;
            end
        end
    end
endmodule

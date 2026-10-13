// Clock actuator bench ABI 1.0. Staging writes never change a pending command.
module tunnel_clockbench (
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
    output wire [79:0] live_now_ns,
    output wire timeline_flush
);
    wire wr_valid;
    wire [9:0] wr_index, rd_index;
    wire [31:0] wr_data;
    wire [3:0] wr_strb;
    reg wr_error, rd_error;
    reg [31:0] rd_data;
    tunnel_test_axil bus (.*);
    reg [31:0] stage [0:11], pending [0:11], event_stage [0:5];
    reg [191:0] rx_pending_data, tx_pending_data;
    reg cmd_pending, snapshot_pending, rx_pending, tx_pending;
    reg rsp_pop, snap_pop, rx_pop, tx_pop, rx_drop, tx_drop;
    reg [31:0] command_count, flush_count, discarded_count;
    wire cmd_ready, cmd_rsp_valid;
    wire [3:0] cmd_rsp_error;
    wire snap_ready, snap_valid;
    wire [47:0] snap_seconds;
    wire [31:0] snap_ns, snap_fraction, snap_epoch;
    wire [63:0] snap_media, snap_timeline, snap_frequency;
    wire [2:0] snap_state;
    wire snap_time_valid, snap_media_valid;
    reg [79:0] snap_now;
    wire [47:0] seconds;
    wire [31:0] nanoseconds, fraction, epoch;
    wire [63:0] media_time, timeline, frequency_ppt, increment_q32;
    wire sample_edge, clock_step, time_valid, media_valid, initialized, time_overflow, media_overflow, rate_96k;
    wire [2:0] clock_state;
    wire rx_ready, tx_ready, rx_valid, tx_valid, rx_overflow, tx_overflow;
    wire [373:0] rx_data, tx_data;
    wire [31:0] rx_level, tx_level, rx_overflows, tx_overflows, rx_flushed, tx_flushed;
    wire action = wr_valid && !wr_error && wr_index == 10'h010;
    wire unused_live = &{1'b0, seconds, nanoseconds, fraction, epoch, media_time, timeline,
        frequency_ppt, increment_q32, sample_edge, clock_step, rx_pending_data[127:117],
        rx_pending_data[95:80], tx_pending_data[127:117], tx_pending_data[95:80]};
    wire [383:0] rx_words = {10'd0, rx_data}, tx_words = {10'd0, tx_data};
    wire [479:0] snapshot_words = {16'd0, snap_now, snap_frequency,
        27'd0, snap_media_valid, snap_time_valid, snap_state, snap_epoch,
        snap_timeline, snap_media, snap_fraction, snap_ns, 16'd0, snap_seconds};
    tunnel_disciplined_clock #(.REF_HZ(25000000), .EVENT_DEPTH(2)) clock_core (
        .clk(clk), .rst(!aresetn), .cmd_valid(cmd_pending), .cmd_ready(cmd_ready),
        .cmd_op(pending[0][2:0]), .cmd_seconds({pending[2], pending[1]}), .cmd_nanoseconds(pending[3]),
        .cmd_delta_ns({pending[7], pending[6], pending[5], pending[4]}),
        .cmd_frequency_ppt({pending[9], pending[8]}), .cmd_epoch(pending[10]),
        .cmd_rate_96k(pending[11][4]), .cmd_time_valid(pending[11][3]), .cmd_state(pending[11][2:0]),
        .cmd_rsp_valid(cmd_rsp_valid), .cmd_rsp_ready(rsp_pop), .cmd_rsp_error(cmd_rsp_error),
        .seconds(seconds), .nanoseconds(nanoseconds), .fraction(fraction), .now_ns(live_now_ns),
        .media_time(media_time), .sample_edge(sample_edge), .clock_step(clock_step), .timestamp_flush(timeline_flush),
        .time_valid(time_valid), .media_valid(media_valid), .initialized(initialized), .time_overflow(time_overflow),
        .media_overflow(media_overflow), .rate_96k(rate_96k), .clock_state(clock_state), .epoch(epoch),
        .timeline(timeline), .frequency_ppt(frequency_ppt), .increment_q32(increment_q32),
        .snapshot_req_valid(snapshot_pending), .snapshot_req_ready(snap_ready), .snapshot_valid(snap_valid),
        .snapshot_ready(snap_pop || timeline_flush),
        .snapshot_seconds(snap_seconds), .snapshot_nanoseconds(snap_ns), .snapshot_fraction(snap_fraction),
        .snapshot_media(snap_media), .snapshot_timeline(snap_timeline), .snapshot_epoch(snap_epoch), .snapshot_state(snap_state),
        .snapshot_time_valid(snap_time_valid), .snapshot_media_valid(snap_media_valid), .snapshot_frequency_ppt(snap_frequency),
        .rx_event_valid(rx_pending), .rx_event_ready(rx_ready), .rx_event_dropped(rx_drop),
        .rx_event_identity(rx_pending_data[79:0]), .rx_event_path(rx_pending_data[96]),
        .rx_event_type(rx_pending_data[100:97]), .rx_event_sequence(rx_pending_data[116:101]),
        .rx_event_cookie(rx_pending_data[191:128]), .rx_timestamp_valid(rx_valid),
        .rx_timestamp_ready(rx_pop), .rx_timestamp_data(rx_data),
        .rx_queue_level(rx_level), .rx_overflow_count(rx_overflows), .rx_flushed_count(rx_flushed), .rx_overflow(rx_overflow),
        .tx_event_valid(tx_pending), .tx_event_ready(tx_ready), .tx_event_dropped(tx_drop),
        .tx_event_identity(tx_pending_data[79:0]), .tx_event_path(tx_pending_data[96]),
        .tx_event_type(tx_pending_data[100:97]), .tx_event_sequence(tx_pending_data[116:101]),
        .tx_event_cookie(tx_pending_data[191:128]), .tx_timestamp_valid(tx_valid),
        .tx_timestamp_ready(tx_pop), .tx_timestamp_data(tx_data),
        .tx_queue_level(tx_level), .tx_overflow_count(tx_overflows), .tx_flushed_count(tx_flushed), .tx_overflow(tx_overflow)
    );
    always @* begin
        wr_error = 0;
        if (wr_index >= 10'h020 && wr_index < 10'h02c) begin end
        else if (wr_index >= 10'h030 && wr_index < 10'h036) begin end
        else if (wr_index == 10'h010) begin
            if (wr_strb != 4'hf || timeline_flush) wr_error = 1;
            case (wr_data)
                1: if (cmd_pending || cmd_rsp_valid || stage[0] > 3 || stage[11][31:5] != 0) wr_error = 1;
                2: if (!cmd_rsp_valid) wr_error = 1;
                3: if (snapshot_pending || snap_valid || cmd_pending) wr_error = 1;
                4: if (!snap_valid) wr_error = 1;
                5: if (rx_pending || !rx_ready || event_stage[2][31:16] != 0 || event_stage[3][31:21] != 0) wr_error = 1;
                6: if (tx_pending || !tx_ready || event_stage[2][31:16] != 0 || event_stage[3][31:21] != 0) wr_error = 1;
                7: if (!rx_valid) wr_error = 1;
                8: if (!tx_valid) wr_error = 1;
                9, 10: begin end
                default: wr_error = 1;
            endcase
        end else wr_error = 1;
        rd_data = 0;
        rd_error = 0;
        case (rd_index)
            0: rd_data = 32'h54434b31;
            1: rd_data = 32'h00010000;
            2: rd_data = 32'h00000007;
            3: rd_data = 25000000;
            4: rd_data = {16'd0, clock_state, rate_96k, tx_overflow, rx_overflow, media_overflow,
                time_overflow, media_valid, time_valid, initialized, tx_pending, rx_pending,
                (snap_valid && !timeline_flush), cmd_rsp_valid, cmd_pending};
            5: rd_data = {28'd0, cmd_rsp_error};
            6: rd_data = command_count;
            7: rd_data = flush_count;
            8: rd_data = rx_level;
            9: rd_data = tx_level;
            10: rd_data = rx_overflows;
            11: rd_data = tx_overflows;
            12: rd_data = rx_flushed;
            13: rd_data = tx_flushed;
            14: rd_data = discarded_count;
            default: begin
                if (rd_index >= 10'h020 && rd_index < 10'h02c) rd_data = stage[rd_index[3:0]];
                else if (rd_index >= 10'h030 && rd_index < 10'h036) rd_data = event_stage[rd_index[2:0]];
                else if (rd_index >= 10'h040 && rd_index < 10'h04f) begin
                    rd_error = !snap_valid || timeline_flush;
                    rd_data = snapshot_words[32 * (rd_index - 10'h040) +: 32];
                end else if (rd_index >= 10'h060 && rd_index < 10'h06c) begin
                    rd_error = !rx_valid;
                    rd_data = rx_words[32 * (rd_index - 10'h060) +: 32];
                end else if (rd_index >= 10'h070 && rd_index < 10'h07c) begin
                    rd_error = !tx_valid;
                    rd_data = tx_words[32 * (rd_index - 10'h070) +: 32];
                end else rd_error = 1;
            end
        endcase
    end
    integer i, b;
    always @(posedge clk) begin
        if (!aresetn) begin
            cmd_pending <= 0; snapshot_pending <= 0; rx_pending <= 0; tx_pending <= 0;
            command_count <= 0; flush_count <= 0; discarded_count <= 0;
            rsp_pop <= 0; snap_pop <= 0; rx_pop <= 0; tx_pop <= 0; rx_drop <= 0; tx_drop <= 0;
            rx_pending_data <= 0; tx_pending_data <= 0; snap_now <= 0;
            for (i = 0; i < 12; i = i + 1) begin stage[i] <= 0; pending[i] <= 0; end
            for (i = 0; i < 6; i = i + 1) event_stage[i] <= 0;
        end else begin
            rsp_pop <= 0; snap_pop <= 0; rx_pop <= 0; tx_pop <= 0; rx_drop <= 0; tx_drop <= 0;
            if (cmd_pending && cmd_ready) begin cmd_pending <= 0; command_count <= command_count + 1'b1; end
            if (snapshot_pending && snap_ready) begin snapshot_pending <= 0; snap_now <= live_now_ns; end
            if (rx_pending && rx_ready) rx_pending <= 0;
            if (tx_pending && tx_ready) tx_pending <= 0;
            if (wr_valid && !wr_error) begin
                if (wr_index >= 10'h020 && wr_index < 10'h02c)
                    for (b = 0; b < 4; b = b + 1) if (wr_strb[b]) stage[wr_index[3:0]][b*8 +: 8] <= wr_data[b*8 +: 8];
                if (wr_index >= 10'h030 && wr_index < 10'h036)
                    for (b = 0; b < 4; b = b + 1) if (wr_strb[b]) event_stage[wr_index[2:0]][b*8 +: 8] <= wr_data[b*8 +: 8];
                if (action) case (wr_data)
                    1: begin cmd_pending <= 1; for (i = 0; i < 12; i = i + 1) pending[i] <= stage[i]; end
                    2: rsp_pop <= 1;
                    3: snapshot_pending <= 1;
                    4: snap_pop <= 1;
                    7: rx_pop <= 1;
                    8: tx_pop <= 1;
                    9: rx_drop <= 1;
                    10: tx_drop <= 1;
                    5: begin rx_pending <= 1; rx_pending_data <= {event_stage[5],event_stage[4],event_stage[3],event_stage[2],event_stage[1],event_stage[0]}; end
                    6: begin tx_pending <= 1; tx_pending_data <= {event_stage[5],event_stage[4],event_stage[3],event_stage[2],event_stage[1],event_stage[0]}; end
                    default: begin end
                endcase
            end
            if (timeline_flush) begin
                rx_pending <= 0; tx_pending <= 0; snapshot_pending <= 0;
                flush_count <= flush_count + 1'b1;
                discarded_count <= discarded_count + 32'(rx_pending) + 32'(tx_pending) + 32'(snapshot_pending);
            end
        end
    end
endmodule

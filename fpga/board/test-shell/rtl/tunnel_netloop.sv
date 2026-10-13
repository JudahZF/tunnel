// Full Ethernet TX to checksum-validating RX bench; synthetic FCS only.
module tunnel_netloop (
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
    input wire [79:0] live_now_ns,
    input wire timeline_flush
);
    wire wr_valid;
    wire [9:0] wr_index, rd_index;
    wire [31:0] wr_data;
    wire [3:0] wr_strb;
    reg wr_error, rd_error;
    reg [31:0] rd_data;
    tunnel_test_axil bus (.*);
    reg [31:0] cfg_stage [0:15], cfg_active [0:15], cfg_pending_data [0:15];
    reg [31:0] beat_stage [0:4], arrival_stage [0:2];
    reg [159:0] beat_data;
    reg cfg_pending, cfg_wait, cfg_ack, cfg_bad, configured, beat_pending, rx_rearm;
    reg [3:0] control;
    reg soft_flush, advance_pulse, rx_pop, input_active;
    reg [31:0] cfg_count, beat_count, flush_count, discarded_count, abort_count;
    reg [31:0] rx_accepted_offset, rx_rejected_offset, rx_overflow_offset;
    reg [31:0] last_rx_reject_id, last_tx_reject_id;
    reg [3:0] last_rx_reject_reason;
    reg [2:0] last_tx_reject_reason;
    reg [10:0] frame_offset;
    reg [79:0] frame_arrival;
    reg frame_bad_fcs, frame_corrupt;
    wire flush = timeline_flush || soft_flush;
    wire blocked = flush || rx_rearm;
    wire action = wr_valid && !wr_error && wr_index == 10'h010;
    wire tx_cfg_ready, rx_cfg_ready, tx_cfg_error, rx_cfg_error;
    wire cfg_take = cfg_pending && tx_cfg_ready && rx_cfg_ready && !blocked;
    wire [511:0] cfg_words = {cfg_pending_data[15],cfg_pending_data[14],cfg_pending_data[13],cfg_pending_data[12],
        cfg_pending_data[11],cfg_pending_data[10],cfg_pending_data[9],cfg_pending_data[8],cfg_pending_data[7],
        cfg_pending_data[6],cfg_pending_data[5],cfg_pending_data[4],cfg_pending_data[3],cfg_pending_data[2],
        cfg_pending_data[1],cfg_pending_data[0]};
    wire [511:0] active_words = {cfg_active[15],cfg_active[14],cfg_active[13],cfg_active[12],
        cfg_active[11],cfg_active[10],cfg_active[9],cfg_active[8],cfg_active[7],cfg_active[6],
        cfg_active[5],cfg_active[4],cfg_active[3],cfg_active[2],cfg_active[1],cfg_active[0]};
    wire [511:0] rx_cfg_words = rx_rearm ? active_words : cfg_words;
    wire unused_fields = &{1'b0, cfg_words[511:492],cfg_words[479:468],cfg_words[383:368],cfg_words[287:272],
        cfg_words[255:235],cfg_words[127:112],cfg_words[63:48], rx_cfg_words[319:0],
        rx_cfg_words[511:492],rx_cfg_words[479:468],rx_cfg_words[383:368],beat_data[159:144],beat_data[31:10]};
    wire tx_ready, mac_valid, mac_ready, mac_last, mac_abort, mac_path;
    wire [7:0] mac_data;
    wire [31:0] mac_id, mac_epoch, tx_accepted, tx_rejected, tx_sent, tx_reject_id;
    wire [79:0] mac_time;
    wire [10:0] mac_length;
    wire tx_reject_valid;
    wire [2:0] tx_reject_reason;
    wire parser_ready, rx_valid, rx_last, rx_ok, rx_empty, rx_path;
    wire [7:0] rx_data;
    wire [79:0] rx_arrival;
    wire [31:0] rx_id, rx_accepted, rx_rejected, rx_overflows, rx_reject_id;
    wire [5:0] rx_dscp;
    wire rx_reject_valid;
    wire [3:0] rx_reject_reason;
    wire release_mac = !control[0] || advance_pulse;
    assign mac_ready = parser_ready && release_mac && !blocked;
    wire mac_take = mac_valid && mac_ready;
    wire [79:0] first_arrival = control[1] ? {arrival_stage[2][15:0],arrival_stage[1],arrival_stage[0]} : live_now_ns;
    wire [79:0] capture_arrival = frame_offset == 0 ? first_arrival : frame_arrival;
    wire capture_bad_fcs = frame_offset == 0 ? control[2] : frame_bad_fcs;
    wire capture_corrupt = frame_offset == 0 ? control[3] : frame_corrupt;
    wire [10:0] checksum_offset = cfg_active[7][9] ? 11'd44 : 11'd40;
    // Flip a checksum byte before RX validation, never its output payload.
    wire [7:0] parser_data = mac_data ^ ((capture_corrupt && frame_offset == checksum_offset) ? 8'd1 : 8'd0);
    tunnel_net_tx #(.PACKET_SLOTS(2)) tx_core (
        .clk(clk), .rst(!aresetn), .clock_step(flush), .cfg_valid(cfg_take), .cfg_ready(tx_cfg_ready), .cfg_error(tx_cfg_error),
        .cfg_src_mac({cfg_words[47:32],cfg_words[31:0]}), .cfg_dst_mac({cfg_words[111:96],cfg_words[95:64]}),
        .cfg_src_ip(cfg_words[159:128]), .cfg_dst_ip(cfg_words[191:160]),
        .cfg_src_port(cfg_words[207:192]), .cfg_dst_port(cfg_words[223:208]), .cfg_dscp(cfg_words[229:224]),
        .cfg_multicast(cfg_words[230]), .cfg_resolved(cfg_words[231]), .cfg_udp_zero(cfg_words[232]),
        .cfg_tagged(cfg_words[233]), .cfg_vlan_tci(cfg_words[271:256]), .cfg_path(cfg_words[234]), .cfg_epoch(cfg_words[319:288]),
        .tx_valid(beat_pending && !blocked), .tx_ready(tx_ready), .tx_data(beat_data[7:0]),
        .tx_last(beat_data[8]), .tx_empty(beat_data[9]), .tx_abort(1'b0),
        .tx_packet_id(beat_data[63:32]), .tx_time_ns(beat_data[143:64]),
        .mac_valid(mac_valid), .mac_ready(mac_ready), .mac_data(mac_data), .mac_last(mac_last), .mac_abort(mac_abort),
        .mac_path(mac_path), .mac_packet_id(mac_id), .mac_epoch(mac_epoch), .mac_time_ns(mac_time), .mac_frame_length(mac_length),
        .accepted_count(tx_accepted), .rejected_count(tx_rejected), .sent_count(tx_sent),
        .reject_valid(tx_reject_valid), .reject_reason(tx_reject_reason), .reject_packet_id(tx_reject_id)
    );
    tunnel_net_rx #(.PACKET_SLOTS(2)) rx_core (
        .clk(clk), .rst(!aresetn || flush), .cfg_valid(cfg_take || (rx_rearm && configured && !flush)),
        .cfg_ready(rx_cfg_ready), .cfg_error(rx_cfg_error),
        .cfg_local_mac({rx_cfg_words[367:352],rx_cfg_words[351:320]}), .cfg_local_ip(rx_cfg_words[415:384]),
        .cfg_group_ip(rx_cfg_words[447:416]), .cfg_media_port(rx_cfg_words[463:448]),
        .cfg_unicast(rx_cfg_words[464]), .cfg_multicast(rx_cfg_words[465]),
        .cfg_untagged(rx_cfg_words[466]), .cfg_tagged(rx_cfg_words[467]), .cfg_vlan_id(rx_cfg_words[491:480]),
        .mac_valid(mac_valid && release_mac && !blocked), .mac_ready(parser_ready), .mac_data(parser_data),
        .mac_last(mac_last), .mac_frame_ok(!capture_bad_fcs), .mac_abort(mac_abort),
        .mac_path(mac_path), .mac_arrival_ns(capture_arrival), .mac_packet_id(mac_id),
        .rx_valid(rx_valid), .rx_ready(rx_pop && !blocked), .rx_data(rx_data), .rx_last(rx_last),
        .rx_frame_ok(rx_ok), .rx_empty(rx_empty), .rx_path(rx_path), .rx_arrival_ns(rx_arrival),
        .rx_packet_id(rx_id), .rx_dscp(rx_dscp), .accepted_count(rx_accepted), .rejected_count(rx_rejected),
        .overflow_count(rx_overflows), .reject_valid(rx_reject_valid), .reject_reason(rx_reject_reason), .reject_packet_id(rx_reject_id)
    );
    always @* begin
        wr_error = 0;
        if (wr_index >= 10'h020 && wr_index < 10'h030) begin end
        else if (wr_index >= 10'h030 && wr_index < 10'h038) begin end
        else if (wr_index == 10'h011) begin
            if (wr_strb != 4'hf || wr_data[31:4] != 0 || frame_offset != 0) wr_error = 1;
        end else if (wr_index == 10'h010) begin
            if (wr_strb != 4'hf || blocked) wr_error = 1;
            case (wr_data)
                1: if (cfg_pending || cfg_wait || cfg_ack || beat_pending || input_active || frame_offset != 0 || mac_valid || rx_valid ||
                    cfg_stage[1][31:16] != 0 || cfg_stage[3][31:16] != 0 || cfg_stage[7][31:11] != 0 ||
                    cfg_stage[8][31:16] != 0 || cfg_stage[11][31:16] != 0 || cfg_stage[14][31:20] != 0 ||
                    cfg_stage[15][31:12] != 0) wr_error = 1;
                2: if (!cfg_ack) wr_error = 1;
                3: if (beat_pending || cfg_pending || cfg_wait || !tx_ready || !configured || beat_stage[0][31:10] != 0 || beat_stage[4][31:16] != 0 || (beat_stage[0][9] && (!beat_stage[0][8] || input_active))) wr_error = 1;
                4: if (!rx_valid || rx_pop) wr_error = 1;
                5, 6: begin end // Explicit abort; explicit queue/stream flush.
                7: if (!mac_valid || !control[0] || advance_pulse) wr_error = 1;
                default: wr_error = 1;
            endcase
        end else wr_error = 1;
        rd_data = 0;
        rd_error = 0;
        case (rd_index)
            0: rd_data = 32'h544e4c31;
            1: rd_data = 32'h00010000;
            2: rd_data = 32'h0000000f;
            3: rd_data = 25000000;
            4: rd_data = {23'd0, rx_rearm, configured, blocked, mac_valid && !blocked,
                rx_valid && !blocked, beat_pending, cfg_bad, cfg_ack, cfg_pending || cfg_wait};
            5: rd_data = tx_accepted;
            6: rd_data = tx_rejected;
            7: rd_data = tx_sent;
            8: rd_data = rx_accepted_offset + rx_accepted;
            9: rd_data = rx_rejected_offset + rx_rejected;
            10: rd_data = rx_overflow_offset + rx_overflows;
            11: rd_data = flush_count;
            12: rd_data = discarded_count;
            13: rd_data = cfg_count;
            14: rd_data = beat_count;
            15: rd_data = abort_count;
            10'h011: rd_data = {28'd0, control};
            10'h012: rd_data = {24'd0, last_rx_reject_reason, 1'b0, last_tx_reject_reason};
            10'h013: rd_data = last_rx_reject_id;
            10'h014: rd_data = last_tx_reject_id;
            10'h018: rd_data = {19'd0, mac_path, 2'd0, mac_abort, mac_last, mac_data};
            10'h019: rd_data = mac_id;
            10'h01a: rd_data = mac_epoch;
            10'h01b: rd_data = {21'd0, mac_length};
            10'h01c: rd_data = mac_time[31:0];
            10'h01d: rd_data = mac_time[63:32];
            10'h01e: rd_data = {16'd0, mac_time[79:64]};
            10'h01f: rd_data = {21'd0, frame_offset};
            10'h040: rd_data = {14'd0, rx_dscp, rx_path, rx_empty, rx_ok, rx_last, rx_data};
            10'h041: rd_data = rx_id;
            10'h042: rd_data = rx_arrival[31:0];
            10'h043: rd_data = rx_arrival[63:32];
            10'h044: rd_data = {16'd0, rx_arrival[79:64]};
            default: begin
                if (rd_index >= 10'h020 && rd_index < 10'h030) rd_data = cfg_stage[rd_index[3:0]];
                else if (rd_index >= 10'h030 && rd_index < 10'h035) rd_data = beat_stage[rd_index[2:0]];
                else if (rd_index >= 10'h035 && rd_index < 10'h038) rd_data = arrival_stage[2'(rd_index-10'h035)];
                else rd_error = 1;
            end
        endcase
        if (rd_index >= 10'h018 && rd_index < 10'h01f && (!mac_valid || blocked)) rd_error = 1;
        if (rd_index >= 10'h040 && rd_index <= 10'h044 && (!rx_valid || blocked)) rd_error = 1;
    end
    integer i, b;
    always @(posedge clk) begin
        if (!aresetn) begin
            cfg_pending <= 0; cfg_wait <= 0; cfg_ack <= 0; cfg_bad <= 0; configured <= 0;
            beat_pending <= 0; rx_rearm <= 0; control <= 0;
            soft_flush <= 0; advance_pulse <= 0; rx_pop <= 0; input_active <= 0; beat_data <= 0;
            cfg_count <= 0; beat_count <= 0; flush_count <= 0; discarded_count <= 0; abort_count <= 0;
            rx_accepted_offset <= 0; rx_rejected_offset <= 0; rx_overflow_offset <= 0;
            last_rx_reject_id <= 0; last_tx_reject_id <= 0; last_rx_reject_reason <= 0; last_tx_reject_reason <= 0;
            frame_offset <= 0; frame_arrival <= 0; frame_bad_fcs <= 0; frame_corrupt <= 0;
            for (i = 0; i < 16; i = i + 1) begin cfg_stage[i] <= 0; cfg_active[i] <= 0; cfg_pending_data[i] <= 0; end
            for (i = 0; i < 5; i = i + 1) beat_stage[i] <= 0;
            for (i = 0; i < 3; i = i + 1) arrival_stage[i] <= 0;
        end else begin
            soft_flush <= 0; advance_pulse <= 0; rx_pop <= 0;
            if (cfg_take) begin
                cfg_pending <= 0; cfg_wait <= 1;
                for (i = 0; i < 16; i = i + 1) cfg_active[i] <= cfg_pending_data[i];
            end
            if (cfg_wait) begin
                cfg_wait <= 0; cfg_ack <= 1; cfg_bad <= tx_cfg_error || rx_cfg_error; cfg_count <= cfg_count + 1'b1;
                if (!tx_cfg_error && !rx_cfg_error) begin
                    configured <= 1;
                end else configured <= 0;
            end
            if (rx_rearm && !flush) rx_rearm <= 0;
            if (beat_pending && tx_ready && !blocked) begin
                beat_pending <= 0; beat_count <= beat_count + 1'b1; input_active <= !beat_data[8];
            end
            if (mac_take) begin
                if (frame_offset == 0) begin frame_arrival <= first_arrival; frame_bad_fcs <= control[2]; frame_corrupt <= control[3]; end
                frame_offset <= mac_last ? 11'd0 : frame_offset + 1'b1;
            end
            if (rx_reject_valid) begin last_rx_reject_id <= rx_reject_id; last_rx_reject_reason <= rx_reject_reason; end
            if (tx_reject_valid) begin last_tx_reject_id <= tx_reject_id; last_tx_reject_reason <= tx_reject_reason; end
            if (wr_valid && !wr_error) begin
                if (wr_index >= 10'h020 && wr_index < 10'h030)
                    for (b = 0; b < 4; b = b + 1) if (wr_strb[b]) cfg_stage[wr_index[3:0]][b*8 +: 8] <= wr_data[b*8 +: 8];
                if (wr_index >= 10'h030 && wr_index < 10'h035)
                    for (b = 0; b < 4; b = b + 1) if (wr_strb[b]) beat_stage[wr_index[2:0]][b*8 +: 8] <= wr_data[b*8 +: 8];
                if (wr_index >= 10'h035 && wr_index < 10'h038)
                    for (b = 0; b < 4; b = b + 1) if (wr_strb[b]) arrival_stage[2'(wr_index-10'h035)][b*8 +: 8] <= wr_data[b*8 +: 8];
                if (wr_index == 10'h011) control <= wr_data[3:0];
                if (action) case (wr_data)
                    1: begin cfg_pending <= 1; for (i = 0; i < 16; i = i + 1) cfg_pending_data[i] <= cfg_stage[i]; end
                    2: cfg_ack <= 0;
                    3: begin beat_pending <= 1; beat_data <= {beat_stage[4],beat_stage[3],beat_stage[2],beat_stage[1],beat_stage[0]}; end
                    4: rx_pop <= 1;
                    5: begin soft_flush <= 1; abort_count <= abort_count + 1'b1; end
                    6: soft_flush <= 1;
                    7: advance_pulse <= 1;
                    default: begin end
                endcase
            end
            if (flush) begin
                cfg_pending <= 0; cfg_wait <= 0; cfg_ack <= 0; beat_pending <= 0;
                advance_pulse <= 0; rx_pop <= 0; input_active <= 0; rx_rearm <= 1;
                frame_offset <= 0; frame_arrival <= 0; frame_bad_fcs <= 0; frame_corrupt <= 0;
                flush_count <= flush_count + 1'b1;
                discarded_count <= discarded_count + 32'(cfg_pending || cfg_wait) + 32'(beat_pending) + 32'(rx_valid) + 32'(mac_valid) + 32'(input_active);
                rx_accepted_offset <= rx_accepted_offset + rx_accepted;
                rx_rejected_offset <= rx_rejected_offset + rx_rejected;
                rx_overflow_offset <= rx_overflow_offset + rx_overflows;
            end
        end
    end
endmodule

// Two C2/N3/96k layouts of ONE flow. First L16, then L8, one Commit(T).
// Identity or swapped channel order; no generic flow table or bank recycling.
module tunnel_runtime_layout (
    input wire clk, rst, clock_step, time_valid,
    input wire [79:0] now_ns,
    input wire cfg_valid,
    output wire cfg_ready,
    output reg cfg_error,
    input wire [31:0] cfg_flow_id, cfg_rate_hz,
    input wire [15:0] cfg_generation, cfg_channels, cfg_sink0, cfg_sink1,
    input wire [7:0] cfg_packet_samples, cfg_latency,
    input wire [63:0] cfg_activate,
    input wire rx_valid,
    output wire rx_ready,
    input wire [7:0] rx_data,
    input wire rx_last, rx_path, rx_frame_ok, rx_empty,
    input wire [79:0] rx_arrival_ns,
    input wire present_valid,
    output wire present_ready,
    input wire [63:0] present_time,
    output wire sample_valid,
    input wire sample_ready,
    output wire signed [23:0] sample_data,
    output wire [15:0] sample_channel,
    output wire [63:0] sample_time,
    output wire sample_last, sample_missing,
    input wire tx_sample_valid,
    output wire tx_sample_ready,
    input wire signed [23:0] tx_sample_data,
    input wire [15:0] tx_sample_channel,
    input wire [63:0] tx_sample_time,
    input wire tx_sample_last,
    output wire tx_valid,
    input wire tx_ready,
    output wire [7:0] tx_data,
    output wire tx_last,
    output wire [31:0] received_count, duplicate_count, late_count, lost_count,
    output wire [31:0] invalid_count, unknown_flow_count, wrong_generation_count,
    output wire [31:0] path_mismatch_count, tx_error_count,
    output reg old_retired,
    output wire [31:0] old_lost_count,
    output wire [1:0] configuration_count
);
    reg armed, next_set, old_swap, next_swap;
    reg [31:0] flow_id;
    reg [15:0] old_generation, next_generation;
    reg [63:0] old_activation, next_activation, tx_next_activation;
    assign configuration_count = {1'b0, armed} + {1'b0, next_set};

    // Small injected-timeline arithmetic. ceil(m*1e9/96000) compares as
    // 3*ns >= m*31250; all operands are widened before addition/multiplication.
    wire [81:0] now_scaled = {2'b0, now_ns} * 82'd3;
    wire [81:0] commit_scaled = {18'd0, cfg_activate} * 82'd31250;
    wire [81:0] presentation_start_scaled = ({18'd0, next_activation} + 82'd16) * 82'd31250;
    wire [4:0] cfg_modulo;
    tunnel_media_modulo #(.MODULUS(24)) alignment (.value(cfg_activate), .remainder(cfg_modulo));

    localparam [1:0] RX_COLLECT = 0, RX_REPLAY = 1, RX_CHECK = 2;
    reg [1:0] rx_state;
    reg [5:0] rx_length, rx_index;
    reg [7:0] packet_bytes [0:34];
    reg [63:0] packet_timestamp;
    reg [79:0] packet_arrival;
    reg packet_path, packet_good, packet_empty;
    wire route_bank = next_set && packet_timestamp >= next_activation;
    wire [1:0] bank_rx_ready;
    assign rx_ready = !rst && !clock_step && rx_state == RX_COLLECT;

    localparam [1:0] CAP_IDLE = 0, CAP_COLLECT = 1, CAP_OUTPUT = 2;
    reg [1:0] capture_state;
    reg capture_bank, capture_swap, output_channel;
    reg [63:0] capture_time;
    reg [23:0] capture_data [0:1];
    reg [1:0] capture_missing;
    wire request_bank = next_set && present_time >= next_activation + 64'd16;
    wire [1:0] bank_present_ready, bank_sample_valid, bank_sample_ready;
    wire [23:0] bank_sample_data [0:1];
    wire [15:0] bank_sample_channel [0:1];
    wire [63:0] bank_sample_time [0:1];
    wire [1:0] bank_sample_last, bank_sample_missing;
    assign present_ready = !rst && !clock_step && capture_state == CAP_IDLE && bank_present_ready[request_bank];
    assign bank_sample_ready[0] = capture_state == CAP_COLLECT && !capture_bank;
    assign bank_sample_ready[1] = capture_state == CAP_COLLECT && capture_bank;
    assign sample_valid = !rst && !clock_step && capture_state == CAP_OUTPUT;
    assign sample_data = capture_data[output_channel];
    assign sample_missing = capture_missing[output_channel];
    assign sample_channel = {15'd0, output_channel};
    assign sample_time = capture_time;
    assign sample_last = output_channel;

    // Canonical source channels enter in order. A complete two-sample frame
    // is immutable while its committed channel order is fed to the packetizer.
    reg source_half, source_full, source_position;
    reg [23:0] source_data [0:1];
    reg [63:0] source_time;
    reg [31:0] source_errors;
    // RX activates at T. TX defers BOTH generation and channel order to the
    // first unstarted N3 packet, as TxFlow::put/first_unstarted require.
    reg tx_cursor_valid, tx_have_completed;
    reg [63:0] tx_cursor, tx_minimum_time;
    reg [1:0] tx_frames;
    wire [1:0] source_modulo, cursor_modulo;
    tunnel_media_modulo #(.MODULUS(3)) source_alignment (.value(source_time), .remainder(source_modulo));
    tunnel_media_modulo #(.MODULUS(3)) cursor_alignment (.value(tx_cursor), .remainder(cursor_modulo));
    wire [63:0] first_unstarted = tx_cursor + (cursor_modulo == 0 ? 64'd0 : 64'd3 - {62'd0, cursor_modulo});
    wire [63:0] commit_tx_activation = tx_cursor_valid && tx_cursor > cfg_activate ? first_unstarted : cfg_activate;
    wire source_continues = tx_frames != 0 && source_time == tx_cursor;
    wire source_starts = source_time >= old_activation && source_modulo == 0 &&
        source_time <= 64'hfffffffffffffffc && (!tx_have_completed || source_time >= tx_minimum_time);
    wire source_frame_ok = source_continues || source_starts;
    wire source_swap = next_set && source_time >= tx_next_activation ? next_swap : old_swap;
    wire source_core_ready;
    wire [31:0] core_tx_errors;
    assign tx_sample_ready = !rst && !clock_step && time_valid && !source_full;
    wire source_take = source_full && source_core_ready && !rst && !clock_step;

    wire config_idle = rx_state == RX_COLLECT && rx_length == 0 &&
        capture_state == CAP_IDLE && !source_half && !source_full;
    wire config_ok = config_idle && cfg_flow_id != 0 && cfg_channels == 2 &&
        cfg_packet_samples == 3 && cfg_rate_hz == 96000 && cfg_modulo == 0 &&
        cfg_activate <= 64'hffffffffffffffdf &&
        ((cfg_sink0 == 0 && cfg_sink1 == 1) || (cfg_sink0 == 1 && cfg_sink1 == 0)) &&
        (!armed ? cfg_latency == 16 :
            (!next_set && cfg_latency == 8 && cfg_flow_id == flow_id &&
             cfg_generation != old_generation && cfg_activate > old_activation &&
             now_scaled <= commit_scaled));
    assign cfg_ready = !rst && !clock_step;
    wire config_take = cfg_valid && cfg_ready && config_ok;

    wire [1:0] bank_cfg_ready, bank_cfg_error, bank_counted, bank_accepted;
    wire [31:0] bank_received [0:1], bank_duplicate [0:1], bank_late [0:1], bank_lost [0:1];
    wire [31:0] bank_invalid [0:1], bank_unknown [0:1], bank_generation [0:1], bank_path [0:1];
    // One Rust flow has ONE loss cursor. A future packet received first starts
    // it in the new segment. Otherwise finish the old segment, then seed T.
    reg first_seen, first_new, loss_handed;
    wire old_counted = !first_seen || first_new || bank_counted[0];
    wire seed_new = next_set && first_seen && !first_new && old_counted && !loss_handed;

    genvar bank;
    generate for (bank = 0; bank < 2; bank = bank + 1) begin : segments
        tunnel_layout_rx_segment #(.LATENCY_SAMPLES(bank == 0 ? 16 : 8)) receiver (
            .clk(clk), .rst(rst), .clock_step(clock_step), .time_valid(time_valid), .now_ns(now_ns),
            .cfg_valid(config_take && armed == (bank == 1)), .cfg_flow_id(cfg_flow_id),
            .cfg_generation(cfg_generation), .cfg_activate(cfg_activate),
            .cfg_ready(bank_cfg_ready[bank]), .cfg_error(bank_cfg_error[bank]),
            .rx_valid(rx_state == RX_REPLAY && route_bank == (bank == 1)),
            .rx_data(packet_bytes[rx_index]), .rx_last(packet_empty || rx_index + 6'd1 == rx_length),
            .rx_path(packet_path), .rx_frame_ok(packet_good), .rx_empty(packet_empty),
            .rx_arrival_ns(packet_arrival), .rx_ready(bank_rx_ready[bank]),
            .present_valid(present_valid && present_ready && request_bank == (bank == 1)),
            .present_time(present_time), .present_ready(bank_present_ready[bank]),
            .sample_ready(bank_sample_ready[bank]), .sample_valid(bank_sample_valid[bank]),
            .sample_data(bank_sample_data[bank]), .sample_channel(bank_sample_channel[bank]),
            .sample_time(bank_sample_time[bank]), .sample_last(bank_sample_last[bank]),
            .sample_missing(bank_sample_missing[bank]),
            .segment_end_valid(bank == 0 && next_set), .segment_end(next_activation),
            .segment_live(bank != 0 || !old_retired),
            .loss_enable(bank == 0 ? (!first_seen || !first_new) : (first_seen && (first_new || loss_handed))),
            .loss_seed_valid(bank == 1 && seed_new), .loss_seed_time(next_activation),
            .segment_counted(bank_counted[bank]), .accepted_pulse(bank_accepted[bank]),
            .received_count(bank_received[bank]), .duplicate_count(bank_duplicate[bank]),
            .late_count(bank_late[bank]), .lost_count(bank_lost[bank]), .invalid_count(bank_invalid[bank]),
            .unknown_flow_count(bank_unknown[bank]), .wrong_generation_count(bank_generation[bank]),
            .path_mismatch_count(bank_path[bank])
        );
    end endgenerate

    assign received_count = bank_received[0] + bank_received[1];
    assign duplicate_count = bank_duplicate[0] + bank_duplicate[1];
    assign late_count = bank_late[0] + bank_late[1];
    assign lost_count = bank_lost[0] + bank_lost[1];
    assign old_lost_count = bank_lost[0];
    assign invalid_count = bank_invalid[0] + bank_invalid[1];
    assign unknown_flow_count = bank_unknown[0] + bank_unknown[1];
    assign wrong_generation_count = bank_generation[0] + bank_generation[1];
    assign path_mismatch_count = bank_path[0] + bank_path[1];
    assign tx_error_count = source_errors + core_tx_errors;

    tunnel_media_tx #(.CHANNELS(2), .PACKET_SAMPLES(3), .RATE_HZ(96000)) transmitter (
        .clk(clk), .rst(rst), .clock_step(clock_step), .time_valid(time_valid), .armed(armed), .flow_id(flow_id),
        .base_generation(old_generation), .base_activation(old_activation), .next_config(next_set),
        .next_generation(next_generation), .next_activation(tx_next_activation),
        .tx_sample_valid(source_full), .tx_sample_data(source_data[source_position ^ source_swap]),
        .tx_sample_channel({15'd0, source_position}), .tx_sample_time(source_time), .tx_sample_last(source_position),
        .tx_sample_ready(source_core_ready), .tx_ready(tx_ready), .tx_valid(tx_valid), .tx_data(tx_data),
        .tx_last(tx_last), .tx_error_count(core_tx_errors)
    );

    // These checks concern our connections, not a waiver for unused internals.
    wire unused_metadata = &{1'b0, bank_cfg_ready, bank_counted[1], bank_sample_time[0], bank_sample_time[1]};
    always @(posedge clk) begin
        if (!rst && !clock_step) begin
            assert (bank_cfg_error == 0);
            if (capture_state == CAP_COLLECT && bank_sample_valid[capture_bank]) begin
                assert (bank_sample_channel[capture_bank] <= 1);
                assert (bank_sample_time[capture_bank] == capture_time);
                assert (bank_sample_last[capture_bank] == bank_sample_channel[capture_bank][0]);
            end
        end
    end

    always @(posedge clk) begin
        if (rst) begin
            armed <= 0; next_set <= 0; old_retired <= 0; old_swap <= 0; next_swap <= 0;
            flow_id <= 0; old_generation <= 0; next_generation <= 0;
            old_activation <= 0; next_activation <= 0; tx_next_activation <= 0; cfg_error <= 0;
        end else begin
            cfg_error <= 0;
            if (!clock_step && cfg_valid && cfg_ready) begin
                cfg_error <= !config_ok;
                if (config_ok) begin
                    if (!armed) begin
                        armed <= 1; flow_id <= cfg_flow_id; old_generation <= cfg_generation;
                        old_activation <= cfg_activate; old_swap <= cfg_sink0 == 1;
                    end else begin
                        next_set <= 1; next_generation <= cfg_generation;
                        next_activation <= cfg_activate; tx_next_activation <= commit_tx_activation;
                        next_swap <= cfg_sink0 == 1;
                    end
                end
            end
            if (!clock_step && time_valid && next_set && old_counted && now_scaled >= presentation_start_scaled)
                old_retired <= 1;
        end
    end

    always @(posedge clk) begin
        if (rst || clock_step) begin
            first_seen <= 0; first_new <= 0; loss_handed <= 0;
            rx_state <= RX_COLLECT; rx_length <= 0; rx_index <= 0;
            packet_timestamp <= 0; packet_arrival <= 0; packet_path <= 0;
            packet_good <= 0; packet_empty <= 0;
            capture_state <= CAP_IDLE; capture_bank <= 0; capture_swap <= 0;
            output_channel <= 0; capture_time <= 0; capture_missing <= 2'b11;
            source_half <= 0; source_full <= 0; source_position <= 0; source_time <= 0;
            tx_cursor_valid <= 0; tx_cursor <= 0; tx_frames <= 0;
            tx_have_completed <= 0; tx_minimum_time <= 0;
            if (rst) source_errors <= 0;
        end else begin
            if (!time_valid) tx_frames <= 0;
            if (!first_seen && |bank_accepted) begin
                first_seen <= 1; first_new <= bank_accepted[1];
            end
            if (seed_new) loss_handed <= 1;
            if (rx_valid && rx_ready) begin
                if (rx_length == 0) begin
                    packet_timestamp <= 0; packet_arrival <= rx_arrival_ns;
                    packet_path <= rx_path; packet_good <= rx_frame_ok && (!rx_empty || rx_last);
                    packet_empty <= rx_empty;
                end else packet_good <= packet_good && rx_frame_ok && !rx_empty;
                if (rx_length >= 8 && rx_length <= 15)
                    packet_timestamp <= {packet_timestamp[55:0], rx_data};
                if (rx_length < 35) packet_bytes[rx_length] <= rx_data;
                if (!rx_empty && rx_length < 35) rx_length <= rx_length + 1'b1;
                if (rx_last) begin rx_state <= RX_REPLAY; rx_index <= 0; end
            end
            if (rx_state == RX_REPLAY && bank_rx_ready[route_bank]) begin
                if (packet_empty || rx_index + 6'd1 == rx_length) rx_state <= RX_CHECK;
                else rx_index <= rx_index + 1'b1;
            end
            if (rx_state == RX_CHECK && bank_rx_ready[route_bank]) begin
                rx_state <= RX_COLLECT; rx_length <= 0;
            end
            if (present_valid && present_ready) begin
                capture_state <= CAP_COLLECT; capture_bank <= request_bank;
                capture_swap <= request_bank ? next_swap : old_swap; capture_time <= present_time;
            end
            if (capture_state == CAP_COLLECT && bank_sample_valid[capture_bank]) begin
                capture_data[bank_sample_channel[capture_bank][0] ^ capture_swap] <= bank_sample_data[capture_bank];
                capture_missing[bank_sample_channel[capture_bank][0] ^ capture_swap] <= bank_sample_missing[capture_bank];
                if (bank_sample_last[capture_bank]) begin capture_state <= CAP_OUTPUT; output_channel <= 0; end
            end
            if (sample_valid && sample_ready) begin
                if (output_channel) capture_state <= CAP_IDLE;
                else output_channel <= 1;
            end
            if (tx_sample_valid && tx_sample_ready) begin
                if (!source_half && tx_sample_channel == 0 && !tx_sample_last) begin
                    source_data[0] <= tx_sample_data; source_time <= tx_sample_time; source_half <= 1;
                end else if (source_half && tx_sample_channel == 1 && tx_sample_last && tx_sample_time == source_time) begin
                    source_data[1] <= tx_sample_data; source_half <= 0; source_full <= 1; source_position <= 0;
                end else begin source_half <= 0; source_errors <= source_errors + 1'b1; end
            end
            if (source_take) begin
                if (source_position) begin
                    source_full <= 0;
                    // Config accepts only an empty frame staging bank, so the
                    // cursor includes every frame consumed by the packetizer.
                    tx_cursor_valid <= source_frame_ok;
                    if (source_frame_ok) begin
                        tx_cursor <= source_time + 64'd1;
                        if (source_continues && tx_frames == 2) begin
                            tx_frames <= 0; tx_have_completed <= 1;
                            tx_minimum_time <= source_time + 64'd1;
                        end else tx_frames <= source_continues ? tx_frames + 1'b1 : 2'd1;
                    end else tx_frames <= 0;
                end
                else source_position <= 1;
            end
        end
    end
endmodule

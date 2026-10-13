// Fixed host profile at the accepted UDP payload boundary: four N12 flows.
// Ingress metadata must stay constant from first through last accepted byte.
// Eight retained header bytes permit streaming routing with bounded storage.
module tunnel_multiflow (
    input wire clk, rst, cfg_valid,
    input wire [79:0] now_ns,
    input wire rx_valid, rx_last, rx_path, rx_frame_ok,
    input wire [7:0] rx_data,
    input wire [79:0] rx_arrival_ns,
    input wire [31:0] rx_packet_id,
    output wire rx_ready,
    input wire source_valid,
    input wire signed [23:0] source_data,
    input wire [15:0] source_channel,
    input wire [63:0] source_time,
    input wire source_last,
    output wire source_ready,
    input wire present_valid,
    input wire [63:0] present_time,
    output wire present_ready,
    input wire sample_ready,
    output wire sample_valid,
    output wire signed [23:0] sample_data,
    output wire [15:0] sample_channel,
    output wire [63:0] sample_time,
    output wire sample_last, sample_missing,
    input wire tx_ready,
    output wire tx_valid, tx_last,
    output wire [7:0] tx_data,
    output wire [1:0] tx_flow,
    output wire cfg_error,
    output reg [31:0] routed_count, unknown_count, refused_count, metadata_count,
    output reg [31:0] ingress_completed,
    output wire [31:0] delivered_packet_id,
    output wire [79:0] delivered_arrival_ns,
    output wire delivered_path,
    output wire [1:0] delivered_flow,
    output wire [3:0][31:0] received, duplicates, late, lost, invalid, unknown, generation, mismatch, tx_errors,
    output wire [3:0] tx_pending,
    output wire [3:0] rx_core_ready,
    output wire [3:0] source_core_ready,
    output wire [3:0] capture_pending,
    output wire [7:0] tx_bank_occupancy,
    output reg [3:0][5:0] ring_occupancy,
    output wire [3:0] prefix_occupancy
);
    localparam [1:0] HEADER = 0, REPLAY = 1, STREAM = 2, DROP = 3;
    reg [1:0] route_state, route_flow;
    reg [3:0] header_count, replay_index;
    reg [7:0] header [0:7];
    reg [23:0] route_id;
    reg [31:0] route_packet_id;
    reg [79:0] route_arrival;
    reg route_path, route_good, route_drift, route_refused;
    reg [11:0] packet_bytes;
    reg prefix_last;
    wire metadata_same = rx_packet_id == route_packet_id && rx_arrival_ns == route_arrival && rx_path == route_path;
    wire known_id = {route_id[23:0], rx_data} >= 32'd42 && {route_id[23:0], rx_data} <= 32'd45;
    wire [3:0] core_cfg_error, core_cfg_ready, core_present_ready, core_sample_valid;
    wire [3:0][23:0] core_sample_data;
    wire [3:0][15:0] core_sample_channel;
    wire [3:0][63:0] core_sample_time;
    wire [3:0] core_sample_last, core_sample_missing;
    wire [3:0] core_tx_valid, core_tx_last;
    wire [3:0][7:0] core_tx_data;
    wire route_valid = route_state == REPLAY || (route_state == STREAM && rx_valid);
    wire [7:0] route_data = route_state == REPLAY ? header[replay_index[2:0]] : rx_data;
    wire route_last = route_state == REPLAY ? (prefix_last && replay_index == 7) : rx_last;
    wire route_frame_ok = route_good && (route_state != STREAM || (rx_frame_ok && metadata_same && packet_bytes < 1472));
    assign rx_ready = !rst && (route_state == HEADER || route_state == DROP ||
                              (route_state == STREAM && rx_core_ready[route_flow]));
    assign prefix_occupancy = route_state == REPLAY ? 4'd8 - replay_index : header_count;
    assign delivered_packet_id = route_packet_id;
    assign delivered_arrival_ns = route_arrival;
    assign delivered_path = route_path;
    assign delivered_flow = route_flow;

    always @(posedge clk) begin
        if (rst) begin
            route_state <= HEADER; route_flow <= 0; header_count <= 0; replay_index <= 0;
            route_id <= 0; route_packet_id <= 0; route_arrival <= 0; route_path <= 0;
            route_good <= 0; route_drift <= 0; route_refused <= 0; packet_bytes <= 0; prefix_last <= 0;
            routed_count <= 0; unknown_count <= 0; refused_count <= 0; metadata_count <= 0; ingress_completed <= 0;
        end else begin
            if (rx_valid && rx_ready) begin
                if (route_state == HEADER) begin
                    header[header_count[2:0]] <= rx_data;
                    header_count <= header_count + 1'b1;
                    route_id <= {route_id[15:0], rx_data};
                    if (header_count == 0) begin
                        route_packet_id <= rx_packet_id; route_arrival <= rx_arrival_ns; route_path <= rx_path;
                        route_good <= rx_frame_ok; route_drift <= 0; route_refused <= !rx_frame_ok; packet_bytes <= 1;
                    end else begin
                        route_good <= route_good && rx_frame_ok && metadata_same;
                        route_drift <= route_drift || !metadata_same;
                        route_refused <= route_refused || !rx_frame_ok || !metadata_same;
                        packet_bytes <= packet_bytes + 1'b1;
                    end
                    if (header_count == 7) begin
                        header_count <= 0; replay_index <= 0; prefix_last <= rx_last;
                        if (known_id) begin
                            route_flow <= 2'({route_id[23:0], rx_data} - 32'd42);
                            route_state <= REPLAY; routed_count <= routed_count + 1'b1;
                        end else begin
                            route_state <= rx_last ? HEADER : DROP;
                            unknown_count <= unknown_count + 1'b1;
                        end
                    end else if (rx_last) begin
                        route_state <= HEADER; header_count <= 0;
                        refused_count <= refused_count + 1'b1;
                    end
                end else begin
                    if (packet_bytes != 4095) packet_bytes <= packet_bytes + 1'b1;
                    route_good <= route_good && rx_frame_ok && metadata_same && packet_bytes < 1472;
                    route_drift <= route_drift || !metadata_same;
                    route_refused <= route_refused || !rx_frame_ok || !metadata_same || packet_bytes >= 1472;
                    if (rx_last) begin
                        route_state <= HEADER; header_count <= 0;
                        if (route_drift || !metadata_same) metadata_count <= metadata_count + 1'b1;
                        if (route_refused || !rx_frame_ok || !metadata_same || packet_bytes >= 1472) refused_count <= refused_count + 1'b1;
                    end
                end
                if (rx_last) ingress_completed <= ingress_completed + 1'b1;
            end
            if (route_state == REPLAY && rx_core_ready[route_flow]) begin
                if (replay_index == 7) begin
                    route_state <= prefix_last ? HEADER : STREAM;
                    if (prefix_last) begin
                        if (route_drift) metadata_count <= metadata_count + 1'b1;
                        if (route_refused) refused_count <= refused_count + 1'b1;
                    end
                end else replay_index <= replay_index + 1'b1;
            end
        end
    end

    wire [1:0] source_flow = source_channel < 40 ? 2'd0 : source_channel < 80 ? 2'd1 : source_channel < 120 ? 2'd2 : 2'd3;
    wire [15:0] source_offset = source_flow == 0 ? 16'd0 : source_flow == 1 ? 16'd40 : source_flow == 2 ? 16'd80 : 16'd120;
    wire [15:0] source_width = source_flow == 3 ? 16'd8 : 16'd40;
    assign source_ready = !rst && source_channel < 128 && source_last == (source_channel == 127) && source_core_ready[source_flow];

    reg capture_active;
    reg [1:0] capture_flow;
    wire [15:0] capture_offset = capture_flow == 0 ? 16'd0 : capture_flow == 1 ? 16'd40 : capture_flow == 2 ? 16'd80 : 16'd120;
    assign present_ready = !rst && !capture_active && (&core_present_ready);
    assign sample_valid = !rst && capture_active && core_sample_valid[capture_flow];
    assign sample_data = core_sample_data[capture_flow];
    assign sample_channel = core_sample_channel[capture_flow] + capture_offset;
    assign sample_time = core_sample_time[capture_flow];
    assign sample_last = capture_flow == 3 && core_sample_last[capture_flow];
    assign sample_missing = core_sample_missing[capture_flow];
    assign capture_pending = core_sample_valid;
    always @(posedge clk) begin
        if (rst) begin capture_active <= 0; capture_flow <= 0; end
        else begin
            if (present_valid && present_ready) begin capture_active <= 1; capture_flow <= 0; end
            if (sample_valid && sample_ready && core_sample_last[capture_flow]) begin
                if (capture_flow == 3) capture_active <= 0;
                else capture_flow <= capture_flow + 1'b1;
            end
        end
    end

    reg tx_locked;
    reg [1:0] tx_selected, round_robin;
    reg [1:0] candidate;
    reg found;
    integer scan;
    always @* begin
        candidate = tx_selected; found = tx_locked;
        if (!tx_locked) begin
            candidate = round_robin;
            for (scan = 0; scan < 4; scan = scan + 1) begin
                if (!found && core_tx_valid[2'(32'(round_robin) + scan)]) begin
                    candidate = 2'(32'(round_robin) + scan); found = 1;
                end
            end
        end
    end
    assign tx_flow = candidate;
    assign tx_valid = !rst && found && core_tx_valid[candidate];
    assign tx_data = core_tx_data[candidate];
    assign tx_last = core_tx_last[candidate];
    assign tx_pending = core_tx_valid;
    always @(posedge clk) begin
        if (rst) begin tx_locked <= 0; tx_selected <= 0; round_robin <= 0; end
        else if (found) begin
            tx_locked <= 1; tx_selected <= candidate;
            if (tx_valid && tx_ready && tx_last) begin tx_locked <= 0; round_robin <= candidate + 1'b1; end
        end
    end
    assign cfg_error = (|core_cfg_error) || (cfg_valid && !(&core_cfg_ready));
    genvar flow;
    generate for (flow = 0; flow < 4; flow = flow + 1) begin : engines
        assign tx_bank_occupancy[2*flow +: 2] = core.tx.bank_full;
        integer ring_index;
        always @* begin
            ring_occupancy[flow] = 0;
            for (ring_index = 0; ring_index < 32; ring_index = ring_index + 1)
                if (core.slot_valid[ring_index]) ring_occupancy[flow] = ring_occupancy[flow] + 1'b1;
        end
        localparam integer CHANNELS = flow == 3 ? 8 : 40;
        tunnel_media_engine #(.CHANNELS(CHANNELS), .PACKET_SAMPLES(12), .LATENCY_SAMPLES(144), .RATE_HZ(96000), .RING_SLOTS(32), .INTERNAL_DELAY_NS(64'd0)) core (
            .clk(clk), .rst(rst), .clock_step(1'b0), .time_valid(1'b1), .now_ns(now_ns),
            .cfg_valid(cfg_valid), .cfg_flow_id(32'(42 + flow)), .cfg_generation(16'd7), .cfg_activate(64'd96000),
            .cfg_ready(core_cfg_ready[flow]), .cfg_error(core_cfg_error[flow]),
            .rx_valid(route_valid && route_flow == 2'(flow)), .rx_data(route_data), .rx_last(route_last), .rx_path(route_path),
            .rx_frame_ok(route_frame_ok), .rx_empty(1'b0), .rx_arrival_ns(route_arrival), .rx_ready(rx_core_ready[flow]),
            .present_valid(present_valid && present_ready), .present_time(present_time), .present_ready(core_present_ready[flow]),
            .sample_ready(sample_ready && capture_active && capture_flow == 2'(flow)), .sample_valid(core_sample_valid[flow]),
            .sample_data(core_sample_data[flow]), .sample_channel(core_sample_channel[flow]), .sample_time(core_sample_time[flow]),
            .sample_last(core_sample_last[flow]), .sample_missing(core_sample_missing[flow]),
            .tx_sample_valid(source_valid && source_ready && source_flow == 2'(flow)), .tx_sample_data(source_data),
            .tx_sample_channel(source_channel - source_offset), .tx_sample_time(source_time),
            .tx_sample_last(source_channel - source_offset == source_width - 1'b1), .tx_sample_ready(source_core_ready[flow]),
            .tx_ready(tx_ready && found && candidate == 2'(flow)), .tx_valid(core_tx_valid[flow]), .tx_data(core_tx_data[flow]), .tx_last(core_tx_last[flow]),
            .received_count(received[flow]), .duplicate_count(duplicates[flow]), .late_count(late[flow]), .lost_count(lost[flow]),
            .invalid_count(invalid[flow]), .unknown_flow_count(unknown[flow]), .wrong_generation_count(generation[flow]),
            .path_mismatch_count(mismatch[flow]), .tx_error_count(tx_errors[flow])
        );
    end endgenerate
endmodule

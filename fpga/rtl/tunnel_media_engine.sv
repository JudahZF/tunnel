// One flow at the UDP payload boundary. See fpga/INTERFACE.md.
// RAM contents are never reset: synchronous valid/tag resets hide stale data.
module tunnel_media_engine #(
    parameter integer CHANNELS = 2,
    parameter integer PACKET_SAMPLES = 3,
    parameter integer LATENCY_SAMPLES = 16,
    parameter integer RATE_HZ = 96000,
    parameter integer RING_SLOTS = 16,
    parameter [63:0] INTERNAL_DELAY_NS = 64'd0
) (
    input wire clk, rst, clock_step, time_valid,
    input wire [79:0] now_ns,
    input wire cfg_valid,
    input wire [31:0] cfg_flow_id,
    input wire [15:0] cfg_generation,
    input wire [63:0] cfg_activate,
    output wire cfg_ready,
    output reg cfg_error,
    input wire rx_valid,
    input wire [7:0] rx_data,
    input wire rx_last, rx_path, rx_frame_ok, rx_empty,
    input wire [79:0] rx_arrival_ns,
    output wire rx_ready,
    input wire present_valid,
    input wire [63:0] present_time,
    output wire present_ready,
    input wire sample_ready,
    output wire sample_valid,
    output wire signed [23:0] sample_data,
    output reg [15:0] sample_channel,
    output reg [63:0] sample_time,
    output reg sample_last, sample_missing,
    input wire tx_sample_valid,
    input wire signed [23:0] tx_sample_data,
    input wire [15:0] tx_sample_channel,
    input wire [63:0] tx_sample_time,
    input wire tx_sample_last,
    output wire tx_sample_ready,
    input wire tx_ready,
    output wire tx_valid,
    output wire [7:0] tx_data,
    output wire tx_last,
    output reg [31:0] received_count, duplicate_count, late_count, lost_count,
    output reg [31:0] invalid_count, unknown_flow_count,
    output reg [31:0] wrong_generation_count, path_mismatch_count,
    output wire [31:0] tx_error_count
);
    localparam integer WORDS = PACKET_SAMPLES * CHANNELS;
    localparam integer PACKET_BYTES = 16 + 3 * WORDS;
    localparam integer SLOT_BITS = (RING_SLOTS < 2) ? 1 : $clog2(RING_SLOTS);
    localparam integer BANK_BITS = $clog2(RING_SLOTS + 1);
    localparam integer WORD_BITS = (WORDS < 2) ? 1 : $clog2(WORDS);
    localparam integer BYTE_BITS = $clog2(PACKET_BYTES + 2);
    localparam integer RAM_WORDS = (RING_SLOTS + 1) * WORDS;
    localparam integer ADDR_BITS = $clog2(RAM_WORDS);
    localparam integer RING_SPAN = RING_SLOTS * PACKET_SAMPLES;
    localparam integer REM_BITS = $clog2(RING_SPAN + 1);
    localparam [79:0] MAX_PTP_NS = 80'd281474976710655999999999;
    localparam [81:0] MAX_NS_SCALED = {2'b0, MAX_PTP_NS} * 82'd3;

    // ns/sample is P/3. Widen before arithmetic. Due/early use 3*ns >= P*m;
    // late/lost use 3*ns > P*m+2, exactly ns > ceil(P*m/3).
    function automatic [81:0] media_scaled(input [64:0] media);
        reg [81:0] widened;
        reg [81:0] a, b, c, s0, c0, s1, c1, s2, c2, s3, c3;
        begin
            widened = {{17{1'b0}}, media};
            // Carry-save reduction leaves one carry-propagating addition.
            // Two complements plus 2 implement the negative shifted terms.
            a = widened << 15;
            b = ~(widened << 10);
            c = ~(widened << 9);
            s0 = a ^ b ^ c;
            c0 = ((a & b) | (a & c) | (b & c)) << 1;
            s1 = s0 ^ c0 ^ (widened << 4);
            c1 = ((s0 & c0) | (s0 & (widened << 4)) | (c0 & (widened << 4))) << 1;
            s2 = s1 ^ c1 ^ (widened << 1);
            c2 = ((s1 & c1) | (s1 & (widened << 1)) | (c1 & (widened << 1))) << 1;
            s3 = s2 ^ c2 ^ 82'd2;
            c3 = ((s2 & c2) | (s2 & 82'd2) | (c2 & 82'd2)) << 1;
            media_scaled = s3 + c3;
            if (RATE_HZ == 48000) media_scaled = media_scaled << 1;
        end
    endfunction
    function automatic [81:0] ns_scaled(input [79:0] ns);
        ns_scaled = ({2'b0, ns} << 1) + {2'b0, ns};
    endfunction

    reg armed;
    reg [31:0] flow_id;
    reg [15:0] base_generation, next_generation;
    reg [63:0] base_activation, next_activation;
    reg next_config;
    reg loss_armed;
    reg [63:0] loss_cursor;
    reg [SLOT_BITS-1:0] loss_slot;

    // Two held generations. A third commit can replace the older map only
    // after its presentation and loss windows. Busy/unsupported configs
    // handshake with cfg_error=1; they do not change the armed flow.
    wire old_config_retired = next_config && time_valid &&
        (ns_scaled(now_ns) > media_scaled({1'b0, next_activation} +
                                         65'(LATENCY_SAMPLES)) + 82'd2) &&
        (!loss_armed || loss_cursor >= next_activation);
    assign cfg_ready = !rst && !clock_step;

    reg [63:0] slot_tag [0:RING_SLOTS-1];
    reg slot_valid [0:RING_SLOTS-1];
    reg slot_accepted [0:RING_SLOTS-1];
    reg slot_seen [0:RING_SLOTS-1];
    reg [BANK_BITS-1:0] slot_bank [0:RING_SLOTS-1];
    reg [BANK_BITS-1:0] staging_bank;
    reg [23:0] packet_ram [0:RAM_WORDS-1];

    localparam RX_BYTES = 1'b0, RX_CHECK = 1'b1;
    reg rx_state;
    reg [BYTE_BITS-1:0] rx_byte_count;
    reg [7:0] rx_kind;
    reg rx_header_path;
    reg [15:0] rx_generation;
    reg [31:0] rx_flow;
    reg [63:0] rx_timestamp;
    reg [79:0] rx_arrival;
    reg rx_interface, rx_good, rx_clock_good;
    reg [1:0] rx_phase;
    reg [15:0] rx_word_prefix;
    reg [WORD_BITS-1:0] rx_word;
    wire [ADDR_BITS-1:0] rx_address = ADDR_BITS'(
        32'(staging_bank) * WORDS + 32'(rx_word));
    assign rx_ready = !rst && !clock_step && rx_state == RX_BYTES;

    wire [REM_BITS-1:0] rx_remainder;
    tunnel_media_modulo #(.MODULUS(RING_SPAN), .BITS(REM_BITS)) rx_modulo (
        .value(rx_timestamp), .remainder(rx_remainder)
    );
    wire [SLOT_BITS-1:0] rx_slot = SLOT_BITS'(rx_remainder / REM_BITS'(PACKET_SAMPLES));
    wire rx_aligned = (rx_remainder % REM_BITS'(PACKET_SAMPLES)) == 0;
    wire rx_map = armed && rx_flow == flow_id && rx_timestamp >= base_activation;
    wire [15:0] applicable_generation =
        (next_config && rx_timestamp >= next_activation) ? next_generation : base_generation;
    wire [64:0] rx_deadline_media = {1'b0, rx_timestamp} + 65'(LATENCY_SAMPLES);
    wire [64:0] rx_loss_media = {1'b0, rx_timestamp} + 65'(2 * LATENCY_SAMPLES);
    wire [64:0] rx_earliest_media = (rx_timestamp < 64'(PACKET_SAMPLES)) ?
        65'd0 : {1'b0, rx_timestamp} - 65'(PACKET_SAMPLES);
    // A representable ns deadline also guarantees timestamp+N fits u64,
    // since L >= 2N and the u64-nanosecond span is smaller than media u64.
    wire rx_times_fit = !rx_deadline_media[64] &&
        media_scaled(rx_deadline_media) <= MAX_NS_SCALED;
    wire rx_early = ns_scaled(rx_arrival) < media_scaled(rx_earliest_media);
    wire [81:0] rx_deadline_scaled = media_scaled(rx_deadline_media) + 82'd2;
    wire [81:0] internal_scaled = ns_scaled({16'd0, INTERNAL_DELAY_NS});
    wire rx_late = internal_scaled > rx_deadline_scaled ? rx_arrival != 0 :
        ns_scaled(rx_arrival) + internal_scaled > rx_deadline_scaled;
    wire rx_seen_in_window = !rx_loss_media[64] &&
        ns_scaled(rx_arrival) <= media_scaled(rx_loss_media) + 82'd2;
    wire rx_same_slot = slot_valid[rx_slot] && slot_tag[rx_slot] == rx_timestamp;
    wire rx_can_record = !slot_valid[rx_slot] || slot_tag[rx_slot] <= rx_timestamp;

    localparam [2:0] INVALID = 3'd0, UNKNOWN = 3'd1, GENERATION = 3'd2,
                     LATE = 3'd3, DUPLICATE = 3'd4, ACCEPT = 3'd5;
    reg [2:0] rx_result;
    always @* begin
        // Invalid time drains datagrams and counts them invalid. The Rust
        // Receiver models valid media time; its caller supplies this gate.
        // Frame/checksum gating precedes the Tunnel checks.
        // Reserved flags are ignored (WIRE-08). Path mismatch is diagnostic,
        // not a drop condition, as in tunnel-media::Receiver::receive.
        if (!rx_clock_good || !time_valid || !rx_good || rx_arrival > MAX_PTP_NS ||
            rx_byte_count < 16 || rx_kind != 0)
            rx_result = INVALID;
        else if (rx_flow == 0 || !rx_map)
            rx_result = UNKNOWN;
        else if (rx_generation != applicable_generation)
            rx_result = GENERATION;
        else if (!rx_aligned || rx_byte_count != BYTE_BITS'(PACKET_BYTES) ||
                 !rx_times_fit || rx_early)
            rx_result = INVALID;
        else if (rx_late)
            rx_result = LATE;
        else if (rx_same_slot && slot_accepted[rx_slot])
            rx_result = DUPLICATE;
        else
            rx_result = ACCEPT;
    end

    reg request_pending, capture_active, capture_missing, capture_valid;
    reg [63:0] requested_time;
    reg [BANK_BITS-1:0] capture_bank;
    reg [ADDR_BITS-1:0] capture_address;
    reg [23:0] capture_word;
    wire [63:0] capture_media = requested_time - 64'(LATENCY_SAMPLES);
    wire [REM_BITS-1:0] capture_remainder;
    tunnel_media_modulo #(.MODULUS(RING_SPAN), .BITS(REM_BITS)) capture_modulo (
        .value(capture_media), .remainder(capture_remainder)
    );
    wire [SLOT_BITS-1:0] capture_slot = SLOT_BITS'(capture_remainder / REM_BITS'(PACKET_SAMPLES));
    wire [REM_BITS-1:0] capture_offset = capture_remainder % REM_BITS'(PACKET_SAMPLES);
    wire [63:0] capture_tag = capture_media - 64'(capture_offset);
    wire capture_available = time_valid && armed &&
        requested_time >= 64'(LATENCY_SAMPLES) && capture_media >= base_activation &&
        slot_valid[capture_slot] && slot_accepted[capture_slot] &&
        slot_tag[capture_slot] == capture_tag;
    wire capture_due = !time_valid || ns_scaled(now_ns) >= media_scaled({1'b0, requested_time});
    wire [ADDR_BITS-1:0] capture_first_address = ADDR_BITS'(
        32'(slot_bank[capture_slot]) * WORDS + 32'(capture_offset) * CHANNELS);
    assign present_ready = !rst && !clock_step && !request_pending && !capture_active;
    assign sample_valid = !rst && !clock_step && capture_valid;
    wire capture_launch = request_pending && capture_due && rx_state != RX_CHECK;
    wire capture_next = sample_valid && sample_ready && !sample_last;
    wire capture_read = (capture_launch && capture_available) ||
        (capture_next && !capture_missing && time_valid);
    wire [ADDR_BITS-1:0] capture_read_address = capture_launch ?
        capture_first_address : capture_address + 1'b1;
    assign sample_data = sample_missing ? 24'd0 : capture_word;

    // Never recycle a bank while a stalled capture frame can still read it.
    // Nor overwrite a record before its loss cursor has inspected it. This
    // lets a time jump catch up at one packet decision per clock, bounded RAM.
    wire replacing_record = rx_can_record && !rx_same_slot && slot_valid[rx_slot];
    wire record_needed = replacing_record && loss_armed && slot_tag[rx_slot] >= loss_cursor;
    wire bank_pinned = capture_active && !capture_missing &&
        capture_bank == slot_bank[rx_slot];
    wire rx_finish = rx_state == RX_CHECK &&
        !(((rx_result == ACCEPT || (rx_result == LATE && rx_seen_in_window)) &&
           rx_can_record && record_needed) ||
          (rx_result == ACCEPT && rx_can_record && bank_pinned));
    wire pending_seen = rx_state == RX_CHECK && rx_timestamp == loss_cursor &&
        (rx_result == ACCEPT || rx_result == DUPLICATE || rx_result == LATE) && rx_seen_in_window;
    wire [64:0] loss_deadline_media = {1'b0, loss_cursor} + 65'(2 * LATENCY_SAMPLES);
    wire loss_due = time_valid && loss_armed && !loss_deadline_media[64] &&
        ns_scaled(now_ns) > media_scaled(loss_deadline_media) + 82'd2;
    // Wait for a datagram's atomic validation before deciding its slot.
    wire loss_may_advance = rx_state == RX_CHECK || (rx_byte_count == 0 && !rx_valid);
    wire [4:0] cfg_remainder;
    tunnel_media_modulo #(.MODULUS(24)) config_modulo (
        .value(cfg_activate), .remainder(cfg_remainder)
    );

    // A bad parameterization must fail elaboration, not build different wire
    // semantics. The undefined module is pruned for every supported build.
    generate
        if (CHANNELS < 1 || 3 * WORDS > 1456 ||
            !(PACKET_SAMPLES == 3 || PACKET_SAMPLES == 6 ||
              PACKET_SAMPLES == 12 || PACKET_SAMPLES == 24) ||
            LATENCY_SAMPLES < 2 * PACKET_SAMPLES ||
            RING_SPAN < 2 * LATENCY_SAMPLES + 2 * PACKET_SAMPLES ||
            !(RATE_HZ == 48000 || RATE_HZ == 96000)) begin : bad_parameters
            TUNNEL_MEDIA_UNSUPPORTED_PARAMETERS invalid_parameters();
        end
    endgenerate

    // Single write port; no asynchronous or whole-array RAM reset.
    always @(posedge clk) begin
        if (!rst && rx_valid && rx_ready && !rx_empty && rx_byte_count >= 16 &&
            rx_byte_count < BYTE_BITS'(PACKET_BYTES) && rx_phase == 2)
            packet_ram[rx_address] <= {rx_word_prefix, rx_data};
        if (!rst && !clock_step && capture_read) capture_word <= packet_ram[capture_read_address];
    end

    integer slot;
    always @(posedge clk) begin
        if (rst) begin
            armed <= 0;
            flow_id <= 0;
            base_generation <= 0;
            next_generation <= 0;
            base_activation <= 0;
            next_activation <= 0;
            next_config <= 0;
            cfg_error <= 0;
            loss_armed <= 0;
            loss_cursor <= 0;
            loss_slot <= 0;
            staging_bank <= BANK_BITS'(RING_SLOTS);
            rx_state <= RX_BYTES;
            rx_byte_count <= 0;
            rx_kind <= 0;
            rx_header_path <= 0;
            rx_generation <= 0;
            rx_flow <= 0;
            rx_timestamp <= 0;
            rx_arrival <= 0;
            rx_interface <= 0;
            rx_good <= 0;
            rx_clock_good <= 0;
            rx_phase <= 0;
            rx_word_prefix <= 0;
            rx_word <= 0;
            received_count <= 0;
            duplicate_count <= 0;
            late_count <= 0;
            lost_count <= 0;
            invalid_count <= 0;
            unknown_flow_count <= 0;
            wrong_generation_count <= 0;
            path_mismatch_count <= 0;
            for (slot = 0; slot < RING_SLOTS; slot = slot + 1) begin
                slot_valid[slot] <= 0;
                slot_accepted[slot] <= 0;
                slot_seen[slot] <= 0;
                slot_tag[slot] <= 0;
                slot_bank[slot] <= BANK_BITS'(slot);
            end
        end else if (clock_step) begin
            // A timeline change flushes data, not configuration or telemetry.
            cfg_error <= 0;
            loss_armed <= 0;
            loss_cursor <= 0;
            loss_slot <= 0;
            staging_bank <= BANK_BITS'(RING_SLOTS);
            rx_state <= RX_BYTES;
            rx_byte_count <= 0;
            rx_kind <= 0;
            rx_header_path <= 0;
            rx_generation <= 0;
            rx_flow <= 0;
            rx_timestamp <= 0;
            rx_arrival <= 0;
            rx_interface <= 0;
            rx_good <= 0;
            rx_clock_good <= 0;
            rx_phase <= 0;
            rx_word_prefix <= 0;
            rx_word <= 0;
            for (slot = 0; slot < RING_SLOTS; slot = slot + 1) begin
                slot_valid[slot] <= 0;
                slot_accepted[slot] <= 0;
                slot_seen[slot] <= 0;
                slot_tag[slot] <= 0;
                slot_bank[slot] <= BANK_BITS'(slot);
            end
        end else begin
            cfg_error <= 0;
            if (cfg_valid && cfg_ready) begin
                if (cfg_flow_id == 0 || cfg_remainder != 0 ||
                    media_scaled({1'b0, cfg_activate} + 65'(2 * LATENCY_SAMPLES)) > MAX_NS_SCALED ||
                    (armed && (cfg_flow_id != flow_id ||
                               cfg_activate <= (next_config ? next_activation : base_activation) ||
                               (next_config && !old_config_retired)))) begin
                    cfg_error <= 1;
                end else if (!armed) begin
                    armed <= 1;
                    flow_id <= cfg_flow_id;
                    base_generation <= cfg_generation;
                    base_activation <= cfg_activate;
                end else begin
                    if (next_config) begin
                        base_generation <= next_generation;
                        base_activation <= next_activation;
                    end
                    next_config <= 1;
                    next_generation <= cfg_generation;
                    next_activation <= cfg_activate;
                end
            end

            if (loss_due && loss_may_advance) begin
                if (!(slot_valid[loss_slot] && slot_tag[loss_slot] == loss_cursor && slot_seen[loss_slot]) &&
                    !pending_seen)
                    lost_count <= lost_count + 1'b1;
                loss_cursor <= loss_cursor + 64'(PACKET_SAMPLES);
                loss_slot <= (loss_slot == SLOT_BITS'(RING_SLOTS - 1)) ?
                    {SLOT_BITS{1'b0}} : loss_slot + 1'b1;
            end

            if (rx_valid && rx_ready) begin
                if (rx_byte_count == 0) begin
                    rx_good <= rx_frame_ok && (!rx_empty || rx_last);
                    rx_clock_good <= time_valid;
                    rx_arrival <= rx_arrival_ns;
                    rx_interface <= rx_path;
                    rx_kind <= rx_empty ? 8'd0 : rx_data;
                    rx_header_path <= 0;
                    rx_generation <= 0;
                    rx_flow <= 0;
                    rx_timestamp <= 0;
                    rx_phase <= 0;
                    rx_word <= 0;
                end else begin
                    rx_good <= rx_good && rx_frame_ok && !rx_empty;
                    rx_clock_good <= rx_clock_good && time_valid;
                    if (rx_byte_count == 1) rx_header_path <= rx_data[0];
                    if (rx_byte_count >= 2 && rx_byte_count <= 3)
                        rx_generation <= {rx_generation[7:0], rx_data};
                    if (rx_byte_count >= 4 && rx_byte_count <= 7)
                        rx_flow <= {rx_flow[23:0], rx_data};
                    if (rx_byte_count >= 8 && rx_byte_count <= 15)
                        rx_timestamp <= {rx_timestamp[55:0], rx_data};
                    if (rx_byte_count >= 16 && rx_byte_count < BYTE_BITS'(PACKET_BYTES)) begin
                        rx_word_prefix <= {rx_word_prefix[7:0], rx_data};
                        if (rx_phase == 2) begin
                            rx_phase <= 0;
                            if (rx_word != WORD_BITS'(WORDS - 1)) rx_word <= rx_word + 1'b1;
                        end else rx_phase <= rx_phase + 1'b1;
                    end
                end
                // Saturation preserves the oversized-datagram error without
                // wrapping a length counter or writing outside staging RAM.
                if (!rx_empty && rx_byte_count != BYTE_BITS'(PACKET_BYTES + 1))
                    rx_byte_count <= rx_byte_count + 1'b1;
                if (rx_last) rx_state <= RX_CHECK;
            end

            if (rx_finish) begin
                rx_state <= RX_BYTES;
                rx_byte_count <= 0;
                if (rx_good && rx_clock_good && time_valid && rx_byte_count >= 16 &&
                    rx_kind == 0 && rx_flow != 0 && rx_header_path != rx_interface)
                    path_mismatch_count <= path_mismatch_count + 1'b1;
                case (rx_result)
                    INVALID: invalid_count <= invalid_count + 1'b1;
                    UNKNOWN: unknown_flow_count <= unknown_flow_count + 1'b1;
                    GENERATION: wrong_generation_count <= wrong_generation_count + 1'b1;
                    DUPLICATE: duplicate_count <= duplicate_count + 1'b1;
                    LATE: begin
                        late_count <= late_count + 1'b1;
                        if (rx_seen_in_window && rx_can_record) begin
                            slot_valid[rx_slot] <= 1;
                            slot_tag[rx_slot] <= rx_timestamp;
                            slot_seen[rx_slot] <= 1;
                            if (!rx_same_slot) slot_accepted[rx_slot] <= 0;
                        end
                    end
                    ACCEPT: begin
                        received_count <= received_count + 1'b1;
                        if (rx_can_record) begin
                            slot_valid[rx_slot] <= 1;
                            slot_tag[rx_slot] <= rx_timestamp;
                            slot_accepted[rx_slot] <= 1;
                            slot_seen[rx_slot] <= 1;
                            // Atomic acceptance: swap the complete staging
                            // bank into the ring; recycle its previous bank.
                            slot_bank[rx_slot] <= staging_bank;
                            staging_bank <= slot_bank[rx_slot];
                        end
                        if (!loss_armed) begin
                            loss_armed <= 1;
                            loss_cursor <= rx_timestamp;
                            loss_slot <= rx_slot;
                        end
                    end
                    default: invalid_count <= invalid_count + 1'b1;
                endcase
            end
        end
    end

    // Capture snapshots the bank/missing decision when the request is due.
    // A pending request is one frame deep. Output registers are held while
    // stalled, including metadata. Reset is the clock-step flush boundary.
    always @(posedge clk) begin
        if (rst || clock_step) begin
            request_pending <= 0;
            capture_active <= 0;
            capture_missing <= 1;
            requested_time <= 0;
            capture_bank <= 0;
            capture_address <= 0;
            capture_valid <= 0;
            sample_channel <= 0;
            sample_time <= 0;
            sample_last <= 0;
            sample_missing <= 1;
        end else begin
            if (present_valid && present_ready) begin
                request_pending <= 1;
                requested_time <= present_time;
            end
            // Let CHECK commit first; a request due on the acceptance cycle
            // sees the complete new bank on the following cycle.
            if (capture_launch) begin
                request_pending <= 0;
                capture_active <= 1;
                capture_missing <= !capture_available;
                capture_bank <= slot_bank[capture_slot];
                capture_address <= capture_first_address;
                capture_valid <= 1;
                sample_channel <= 0;
                sample_time <= requested_time;
                sample_last <= CHANNELS == 1;
                sample_missing <= !capture_available;
            end else if (sample_valid && sample_ready) begin
                if (sample_last) begin
                    capture_valid <= 0;
                    capture_active <= 0;
                end else begin
                    capture_address <= capture_address + 1'b1;
                    sample_channel <= sample_channel + 1'b1;
                    sample_last <= sample_channel == 16'(CHANNELS - 2);
                    sample_missing <= capture_missing || !time_valid;
                end
            end
        end
    end

    tunnel_media_tx #(
        .CHANNELS(CHANNELS), .PACKET_SAMPLES(PACKET_SAMPLES), .RATE_HZ(RATE_HZ)
    ) tx (
        .clk(clk), .rst(rst), .clock_step(clock_step), .time_valid(time_valid),
        .armed(armed), .flow_id(flow_id),
        .base_generation(base_generation), .base_activation(base_activation),
        .next_config(next_config), .next_generation(next_generation), .next_activation(next_activation),
        .tx_sample_valid(tx_sample_valid), .tx_sample_data(tx_sample_data),
        .tx_sample_channel(tx_sample_channel), .tx_sample_time(tx_sample_time),
        .tx_sample_last(tx_sample_last), .tx_sample_ready(tx_sample_ready),
        .tx_ready(tx_ready), .tx_valid(tx_valid), .tx_data(tx_data), .tx_last(tx_last),
        .tx_error_count(tx_error_count)
    );
endmodule

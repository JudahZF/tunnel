// Independent path-A packetizer with one bounded packet buffer.
module tunnel_media_tx #(
    parameter integer CHANNELS = 2,
    parameter integer PACKET_SAMPLES = 3,
    parameter integer RATE_HZ = 96000
) (
    input wire clk, rst, time_valid, armed,
    input wire [31:0] flow_id,
    input wire [15:0] base_generation, next_generation,
    input wire [63:0] base_activation, next_activation,
    input wire next_config,
    input wire tx_sample_valid,
    input wire signed [23:0] tx_sample_data,
    input wire [15:0] tx_sample_channel,
    input wire [63:0] tx_sample_time,
    input wire tx_sample_last,
    output wire tx_sample_ready,
    input wire tx_ready,
    output wire tx_valid,
    output reg [7:0] tx_data,
    output wire tx_last,
    output reg [31:0] tx_error_count
);
    localparam integer WORDS = CHANNELS * PACKET_SAMPLES;
    localparam integer WORD_BITS = (WORDS < 2) ? 1 : $clog2(WORDS);
    localparam [80:0] MAX_NS_SCALED = {17'b0, 64'hffffffffffffffff} * 81'd3;
    localparam [1:0] COLLECT = 2'd0, HEADER = 2'd1, LOAD = 2'd2, PAYLOAD = 2'd3;
    reg [1:0] state;
    reg collecting;
    reg [15:0] expected_channel;
    reg [WORD_BITS-1:0] write_word, read_word;
    reg [63:0] packet_time, expected_time, next_packet_time;
    reg have_next_time;
    reg [15:0] packet_generation;
    reg [31:0] packet_flow;
    reg [3:0] header_byte;
    reg [1:0] payload_byte;
    reg [23:0] word_buffer;
    reg [23:0] sample_ram [0:WORDS-1];
    wire [$clog2(PACKET_SAMPLES)-1:0] sample_remainder;
    tunnel_media_modulo #(.MODULUS(PACKET_SAMPLES)) source_modulo (
        .value(tx_sample_time), .remainder(sample_remainder)
    );
    wire [80:0] time_end = {17'b0, tx_sample_time} + 81'(PACKET_SAMPLES);
    wire [80:0] time_scaled_96 = (time_end << 15) - (time_end << 10) -
        (time_end << 9) + (time_end << 4) + (time_end << 1);
    wire [80:0] time_scaled = (RATE_HZ == 48000) ? time_scaled_96 << 1 : time_scaled_96;

    wire first_sample_ok = armed && tx_sample_channel == 0 &&
        tx_sample_time >= base_activation &&
        sample_remainder == 0 &&
        (!have_next_time || tx_sample_time >= next_packet_time) &&
        time_scaled <= MAX_NS_SCALED &&
        tx_sample_last == (CHANNELS == 1);
    wire following_sample_ok = tx_sample_channel == expected_channel &&
        tx_sample_time == expected_time && tx_sample_last == (expected_channel == 16'(CHANNELS - 1));
    // A gap between complete source frames drops an unfinished packet, then
    // starts at this aligned frame, matching TxFlow::send's cursor restart.
    wire source_restart = collecting && expected_channel == 0 &&
        tx_sample_time != expected_time && first_sample_ok;
    wire source_ok = time_valid &&
        ((collecting && !source_restart) ? following_sample_ok : first_sample_ok);
    assign tx_sample_ready = !rst && time_valid && state == COLLECT;
    // Invalid time pauses a packet byte without changing its data/index.
    // The external clock adapter must reset and re-arm after a clock step.
    assign tx_valid = !rst && time_valid && (state == HEADER || state == PAYLOAD);
    assign tx_last = state == PAYLOAD && read_word == WORD_BITS'(WORDS - 1) && payload_byte == 2;

    always @* begin
        tx_data = 0;
        if (state == HEADER) begin
            case (header_byte)
                0, 1: tx_data = 0;
                2: tx_data = packet_generation[15:8];
                3: tx_data = packet_generation[7:0];
                4: tx_data = packet_flow[31:24];
                5: tx_data = packet_flow[23:16];
                6: tx_data = packet_flow[15:8];
                7: tx_data = packet_flow[7:0];
                8: tx_data = packet_time[63:56];
                9: tx_data = packet_time[55:48];
                10: tx_data = packet_time[47:40];
                11: tx_data = packet_time[39:32];
                12: tx_data = packet_time[31:24];
                13: tx_data = packet_time[23:16];
                14: tx_data = packet_time[15:8];
                15: tx_data = packet_time[7:0];
                default: tx_data = 0;
            endcase
        end else if (state == PAYLOAD) begin
            case (payload_byte)
                0: tx_data = word_buffer[23:16];
                1: tx_data = word_buffer[15:8];
                2: tx_data = word_buffer[7:0];
                default: tx_data = 0;
            endcase
        end
    end

    always @(posedge clk) begin
        if (!rst && tx_sample_valid && tx_sample_ready && source_ok)
            sample_ram[(collecting && !source_restart) ? write_word : {WORD_BITS{1'b0}}] <= tx_sample_data;
        if (!rst && state == LOAD && time_valid) word_buffer <= sample_ram[read_word];
    end

    always @(posedge clk) begin
        if (rst) begin
            state <= COLLECT;
            collecting <= 0;
            expected_channel <= 0;
            write_word <= 0;
            read_word <= 0;
            packet_time <= 0;
            expected_time <= 0;
            next_packet_time <= 0;
            have_next_time <= 0;
            packet_generation <= 0;
            packet_flow <= 0;
            header_byte <= 0;
            payload_byte <= 0;
            tx_error_count <= 0;
        end else begin
            if (state == COLLECT && !time_valid) collecting <= 0;
            if (tx_sample_valid && tx_sample_ready) begin
                if (!source_ok) begin
                    tx_error_count <= tx_error_count + 1'b1;
                    collecting <= 0;
                    expected_channel <= 0;
                    write_word <= 0;
                end else if (!collecting || source_restart) begin
                    collecting <= 1;
                    packet_time <= tx_sample_time;
                    packet_flow <= flow_id;
                    packet_generation <= (next_config && tx_sample_time >= next_activation) ?
                        next_generation : base_generation;
                    write_word <= WORD_BITS'(1);
                    if (CHANNELS == 1) begin
                        expected_channel <= 0;
                        expected_time <= tx_sample_time + 1'b1;
                    end else begin
                        expected_channel <= 1;
                        expected_time <= tx_sample_time;
                    end
                end else if (write_word == WORD_BITS'(WORDS - 1)) begin
                    collecting <= 0;
                    state <= HEADER;
                    header_byte <= 0;
                    read_word <= 0;
                    payload_byte <= 0;
                    next_packet_time <= packet_time + 64'(PACKET_SAMPLES);
                    have_next_time <= 1;
                end else begin
                    write_word <= write_word + 1'b1;
                    if (expected_channel == 16'(CHANNELS - 1)) begin
                        expected_channel <= 0;
                        expected_time <= expected_time + 1'b1;
                    end else expected_channel <= expected_channel + 1'b1;
                end
            end
            if (time_valid) begin
                case (state)
                    HEADER: if (tx_ready) begin
                        if (header_byte == 15) state <= LOAD;
                        else header_byte <= header_byte + 1'b1;
                    end
                    LOAD: begin
                        state <= PAYLOAD;
                        payload_byte <= 0;
                    end
                    PAYLOAD: if (tx_ready) begin
                        if (payload_byte == 2) begin
                            if (read_word == WORD_BITS'(WORDS - 1)) state <= COLLECT;
                            else begin
                                read_word <= read_word + 1'b1;
                                state <= LOAD;
                            end
                        end else payload_byte <= payload_byte + 1'b1;
                    end
                    default: begin end
                endcase
            end
        end
    end
endmodule

// Two bounded packet banks overlap source collection with byte transmission.
module tunnel_media_tx #(
    parameter integer CHANNELS = 2,
    parameter integer PACKET_SAMPLES = 3,
    parameter integer RATE_HZ = 96000
) (
    input wire clk, rst, clock_step, time_valid, armed,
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
    localparam integer ADDR_BITS = $clog2(2 * WORDS);
    localparam [79:0] MAX_PTP_NS = 80'd281474976710655999999999;
    localparam [81:0] MAX_NS_SCALED = {2'b0, MAX_PTP_NS} * 82'd3;
    localparam [1:0] IDLE = 2'd0, HEADER = 2'd1, PAYLOAD = 2'd2;
    reg [1:0] state, bank_full;
    reg write_bank, read_bank, collecting;
    reg [15:0] expected_channel;
    reg [WORD_BITS-1:0] write_word, read_word;
    reg [63:0] packet_time [0:1];
    reg [15:0] packet_generation [0:1];
    reg [31:0] packet_flow [0:1];
    reg [63:0] expected_time, next_packet_time;
    reg have_next_time;
    reg [3:0] header_byte;
    reg [1:0] payload_byte;
    reg [23:0] word_buffer, read_data;
    reg [23:0] sample_ram [0:2*WORDS-1];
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
    wire [$clog2(PACKET_SAMPLES)-1:0] sample_remainder;
    tunnel_media_modulo #(.MODULUS(PACKET_SAMPLES)) source_modulo (
        .value(tx_sample_time), .remainder(sample_remainder)
    );
    wire [64:0] time_end = {1'b0, tx_sample_time} + 65'(PACKET_SAMPLES);
    wire [81:0] time_scaled = media_scaled(time_end);
    wire first_sample_ok = armed && tx_sample_channel == 0 &&
        tx_sample_time >= base_activation && sample_remainder == 0 &&
        (!have_next_time || tx_sample_time >= next_packet_time) &&
        !time_end[64] && time_scaled <= MAX_NS_SCALED &&
        tx_sample_last == (CHANNELS == 1);
    wire following_sample_ok = tx_sample_channel == expected_channel &&
        tx_sample_time == expected_time &&
        tx_sample_last == (expected_channel == 16'(CHANNELS - 1));
    wire source_restart = collecting && expected_channel == 0 &&
        tx_sample_time != expected_time && first_sample_ok;
    wire source_ok = time_valid &&
        ((collecting && !source_restart) ? following_sample_ok : first_sample_ok);
    assign tx_sample_ready = !rst && !clock_step && time_valid && !bank_full[write_bank];
    assign tx_valid = !rst && !clock_step && time_valid && (state == HEADER || state == PAYLOAD);
    assign tx_last = state == PAYLOAD && read_word == WORD_BITS'(WORDS - 1) && payload_byte == 2;
    wire [WORD_BITS-1:0] store_word = (collecting && !source_restart) ? write_word : {WORD_BITS{1'b0}};
    wire [ADDR_BITS-1:0] store_address = ADDR_BITS'(32'(write_bank) * WORDS + 32'(store_word));
    // A synchronous read prefetches the next word during the three current bytes.
    wire [WORD_BITS-1:0] prefetch_word = state == HEADER ? {WORD_BITS{1'b0}} :
        (read_word == WORD_BITS'(WORDS - 1) ? read_word : read_word + 1'b1);
    wire [ADDR_BITS-1:0] prefetch_address = ADDR_BITS'(32'(read_bank) * WORDS + 32'(prefetch_word));

    always @* begin
        tx_data = 0;
        if (state == HEADER) begin
            case (header_byte)
                0, 1: tx_data = 0;
                2: tx_data = packet_generation[read_bank][15:8];
                3: tx_data = packet_generation[read_bank][7:0];
                4: tx_data = packet_flow[read_bank][31:24];
                5: tx_data = packet_flow[read_bank][23:16];
                6: tx_data = packet_flow[read_bank][15:8];
                7: tx_data = packet_flow[read_bank][7:0];
                8: tx_data = packet_time[read_bank][63:56];
                9: tx_data = packet_time[read_bank][55:48];
                10: tx_data = packet_time[read_bank][47:40];
                11: tx_data = packet_time[read_bank][39:32];
                12: tx_data = packet_time[read_bank][31:24];
                13: tx_data = packet_time[read_bank][23:16];
                14: tx_data = packet_time[read_bank][15:8];
                15: tx_data = packet_time[read_bank][7:0];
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
        if (!rst && !clock_step && tx_sample_valid && tx_sample_ready && source_ok)
            sample_ram[store_address] <= tx_sample_data;
        if (!rst && !clock_step && time_valid && (state == HEADER || state == PAYLOAD))
            read_data <= sample_ram[prefetch_address];
    end

    always @(posedge clk) begin
        if (rst || clock_step) begin
            state <= IDLE;
            bank_full <= 0;
            write_bank <= 0;
            read_bank <= 0;
            collecting <= 0;
            expected_channel <= 0;
            expected_time <= 0;
            write_word <= 0;
            read_word <= 0;
            next_packet_time <= 0;
            have_next_time <= 0;
            header_byte <= 0;
            payload_byte <= 0;
            word_buffer <= 0;
            packet_time[0] <= 0;
            packet_time[1] <= 0;
            packet_generation[0] <= 0;
            packet_generation[1] <= 0;
            packet_flow[0] <= 0;
            packet_flow[1] <= 0;
            if (rst) tx_error_count <= 0;
        end else begin
            if (!time_valid) collecting <= 0;
            if (tx_sample_valid && tx_sample_ready) begin
                if (!source_ok) begin
                    tx_error_count <= tx_error_count + 1'b1;
                    collecting <= 0;
                    expected_channel <= 0;
                    write_word <= 0;
                end else if (!collecting || source_restart) begin
                    collecting <= 1;
                    packet_time[write_bank] <= tx_sample_time;
                    packet_flow[write_bank] <= flow_id;
                    packet_generation[write_bank] <= (next_config && tx_sample_time >= next_activation) ?
                        next_generation : base_generation;
                    write_word <= WORD_BITS'(1);
                    expected_channel <= CHANNELS == 1 ? 16'd0 : 16'd1;
                    expected_time <= tx_sample_time + (CHANNELS == 1 ? 64'd1 : 64'd0);
                end else if (write_word == WORD_BITS'(WORDS - 1)) begin
                    collecting <= 0;
                    bank_full[write_bank] <= 1;
                    next_packet_time <= packet_time[write_bank] + 64'(PACKET_SAMPLES);
                    have_next_time <= 1;
                    write_bank <= !write_bank;
                    expected_channel <= 0;
                    write_word <= 0;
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
                    IDLE: if (bank_full[read_bank]) begin
                        state <= HEADER;
                        header_byte <= 0;
                        read_word <= 0;
                        payload_byte <= 0;
                    end
                    HEADER: if (tx_ready) begin
                        if (header_byte == 15) begin
                            state <= PAYLOAD;
                            word_buffer <= read_data;
                        end else header_byte <= header_byte + 1'b1;
                    end
                    PAYLOAD: if (tx_ready) begin
                        if (payload_byte == 2) begin
                            payload_byte <= 0;
                            if (read_word == WORD_BITS'(WORDS - 1)) begin
                                state <= IDLE;
                                bank_full[read_bank] <= 0;
                                read_bank <= !read_bank;
                            end else begin
                                read_word <= read_word + 1'b1;
                                word_buffer <= read_data;
                            end
                        end else payload_byte <= payload_byte + 1'b1;
                    end
                    default: begin end
                endcase
            end
        end
    end
endmodule

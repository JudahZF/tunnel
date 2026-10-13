// Exact TIME-01/TIME-02 command converter. One request at a time; results
// remain stable until rsp_ready. Seconds input is wider than PTP so malformed
// host commands report range instead of silently truncating the field.
// No multiplication or division operators: fixed shift/add scaling and a
// 64-cycle restoring divider. Conversion latency is bounded by 130 clocks.
module tunnel_time_convert (
    input wire clk,
    input wire rst,
    input wire req_valid,
    output wire req_ready,
    input wire req_op,              // 0: floor PTP -> media; 1: ceil media -> PTP
    input wire req_rate_96k,
    input wire [63:0] req_seconds,
    input wire [31:0] req_nanoseconds,
    input wire [63:0] req_media,
    output reg rsp_valid,
    input wire rsp_ready,
    output reg [1:0] rsp_error,     // 0: success; 1: range; 2: overflow
    output reg [63:0] rsp_media,
    output reg [47:0] rsp_seconds,
    output reg [31:0] rsp_nanoseconds
);
    localparam [1:0] IDLE = 2'd0, FROM_DIV = 2'd1, SECONDS_DIV = 2'd2, NANOS_DIV = 2'd3;
    reg [1:0] state;
    reg [6:0] remaining;
    reg [63:0] dividend;
    reg [62:0] quotient;
    reg [16:0] remainder;
    reg [16:0] divisor;
    reg [64:0] base_media;
    reg [63:0] media;
    reg [47:0] seconds;
    reg rate_96k;

    function automatic [64:0] times_rate(input [47:0] value, input high_rate);
        reg [64:0] wide_value;
        begin
            wide_value = {17'b0, value};
            // 48000 = 2^15 + 2^13 + 2^12 + 2^11 + 2^9 + 2^8 + 2^7.
            times_rate = (wide_value << 15) + (wide_value << 13) +
                         (wide_value << 12) + (wide_value << 11) +
                         (wide_value << 9) + (wide_value << 8) + (wide_value << 7);
            if (high_rate) times_rate = times_rate << 1;
        end
    endfunction

    // Reduce 1e9/R to 62500/3 or 31250/3 before scaling. This keeps
    // the fractional dividend below 2^32 and the divider remainder at 17 bits.
    function automatic [32:0] fractional_ns(input [16:0] value, input high_rate);
        reg [32:0] wide_value;
        begin
            wide_value = {16'b0, value};
            // 31250 = 2^14 + 2^13 + 2^12 + 2^11 + 2^9 + 2^4 + 2^1.
            fractional_ns = (wide_value << 14) + (wide_value << 13) +
                            (wide_value << 12) + (wide_value << 11) +
                            (wide_value << 9) + (wide_value << 4) + (wide_value << 1);
            if (!high_rate) fractional_ns = fractional_ns << 1;
        end
    endfunction

    wire [17:0] trial = {remainder, dividend[63]};
    wire subtract = trial >= {1'b0, divisor};
    wire [17:0] next_remainder = subtract ? trial - {1'b0, divisor} : trial;
    wire [63:0] next_quotient = {quotient, subtract};
    wire [64:0] converted_media = base_media + {1'b0, next_quotient};
    wire [33:0] nanos_product = ({2'b0, req_nanoseconds} << 1) + {2'b0, req_nanoseconds};
    wire [32:0] nanos_fraction = fractional_ns(next_remainder[16:0], rate_96k);
    wire [63:0] rounded_nanos = next_quotient + 64'(next_remainder != 0);

    assign req_ready = !rst && state == IDLE && (!rsp_valid || rsp_ready);

    always @(posedge clk) begin
        if (rst) begin
            state <= IDLE;
            remaining <= 0;
            dividend <= 0;
            quotient <= 0;
            remainder <= 0;
            divisor <= 0;
            base_media <= 0;
            media <= 0;
            seconds <= 0;
            rate_96k <= 0;
            rsp_valid <= 0;
            rsp_error <= 0;
            rsp_media <= 0;
            rsp_seconds <= 0;
            rsp_nanoseconds <= 0;
        end else begin
            if (rsp_valid && rsp_ready) rsp_valid <= 0;
            if (req_valid && req_ready) begin
                rsp_error <= 0;
                rsp_media <= 0;
                rsp_seconds <= 0;
                rsp_nanoseconds <= 0;
                quotient <= 0;
                remainder <= 0;
                remaining <= 64;
                rate_96k <= req_rate_96k;
                media <= req_media;
                if (!req_op && (req_seconds[63:48] != 0 || req_nanoseconds >= 32'd1000000000)) begin
                    rsp_error <= 1;
                    rsp_valid <= 1;
                end else if (!req_op) begin
                    base_media <= times_rate(req_seconds[47:0], req_rate_96k);
                    dividend <= {32'b0, nanos_product[31:0]};
                    divisor <= req_rate_96k ? 17'd31250 : 17'd62500;
                    state <= FROM_DIV;
                end else begin
                    dividend <= req_media;
                    divisor <= req_rate_96k ? 17'd96000 : 17'd48000;
                    state <= SECONDS_DIV;
                end
            end else if (state != IDLE) begin
                dividend <= {dividend[62:0], 1'b0};
                quotient <= next_quotient[62:0];
                remainder <= next_remainder[16:0];
                remaining <= remaining - 1'b1;
                if (remaining == 1) begin
                    if (state == FROM_DIV) begin
                        rsp_error <= converted_media[64] ? 2'd2 : 2'd0;
                        rsp_media <= converted_media[64] ? 64'd0 : converted_media[63:0];
                        rsp_valid <= 1;
                        state <= IDLE;
                    end else if (state == SECONDS_DIV) begin
                        if (next_quotient[63:48] != 0) begin
                            rsp_error <= 2;
                            rsp_valid <= 1;
                            state <= IDLE;
                        end else begin
                            seconds <= next_quotient[47:0];
                            dividend <= {31'b0, nanos_fraction};
                            divisor <= 17'd3;
                            quotient <= 0;
                            remainder <= 0;
                            remaining <= 64;
                            state <= NANOS_DIV;
                        end
                    end else begin
                        assert (rounded_nanos[63:32] == 0);
                        assert (rounded_nanos < 64'd1000000000);
                        rsp_media <= media;
                        rsp_seconds <= seconds;
                        rsp_nanoseconds <= rounded_nanos[31:0];
                        rsp_valid <= 1;
                        state <= IDLE;
                    end
                end
            end
        end
    end
    // Divisors never exceed 96000, so each reduced remainder fits 17 bits.
    always @(posedge clk) begin
        if (!rst && state != IDLE) begin
            assert (divisor != 0);
            assert (!next_remainder[17]);
            assert (remainder < divisor);
        end
        if (!rst && req_valid && req_ready && !req_op &&
            req_seconds[63:48] == 0 && req_nanoseconds < 32'd1000000000)
            assert (nanos_product[33:32] == 0);
    end
endmodule

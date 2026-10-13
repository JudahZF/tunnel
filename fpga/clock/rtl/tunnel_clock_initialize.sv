// Exact seed/step conversion using shared serial multiplication/division.
// External commands accept on edge 513 including the start edge. For STEP,
// predict that edge's pre-tick clock (512 unchanged increments) so preparation
// never stops the live clock or changes the requested relative step.
// Constant addends (seed nanoseconds, the +1 sample and the +2 rounding term)
// start the product register instead of following the last multiply or
// divide step, so no carry chain feeds another in one clock (125 MHz).
module tunnel_clock_initialize (
    input wire clk, rst, start, consume, is_step,
    input wire [63:0] req_seconds,
    input wire [31:0] req_nanoseconds,
    input wire signed [127:0] req_delta_ns,
    input wire [79:0] now_ns,
    input wire [31:0] fraction,
    input wire [63:0] increment_q32,
    input wire rate_96k,
    output wire busy, valid,
    output reg [3:0] error,
    output reg [47:0] result_seconds,
    output reg [31:0] result_nanoseconds, result_fraction,
    output reg [79:0] result_ns,
    output reg [63:0] result_media,
    output reg result_media_overflow,
    output reg [47:0] result_distance_q32,
    output reg [1:0] result_remainder
);
    localparam [2:0] IDLE = 0, STEP_ADD = 1, STEP_CHECK = 2,
        MULTIPLY = 3, DIVIDE = 4, WAIT_RESULT = 5;
    localparam [79:0] MAX_NS = 80'd281474976710655999999999;
    reg [2:0] state;
    reg [1:0] phase;
    reg [9:0] delay_count;
    reg done, rate_reg;
    reg signed [127:0] delta_reg;
    reg [111:0] predicted_time;
    reg signed [128:0] stepped_time;
    reg [111:0] product, multiplicand;
    reg [29:0] multiplier;
    reg [7:0] count;
    reg [127:0] dividend;
    reg [15:0] distance_quotient;
    reg [79:0] remainder_reg, divisor;
    wire [111:0] next_product = product + (multiplier[0] ? multiplicand : 112'd0);
    wire [80:0] shifted_remainder = {remainder_reg, dividend[127]};
    wire [80:0] difference = shifted_remainder - {1'b0, divisor};
    wire [79:0] next_remainder = difference[80] ? shifted_remainder[79:0] : difference[79:0];
    wire [127:0] next_dividend = {dividend[126:0], !difference[80]};
    assign busy = state != IDLE;
    assign valid = done && delay_count == 0;
    always @(posedge clk) begin
        if (rst) begin
            state <= IDLE;
            phase <= 0;
            delay_count <= 0;
            done <= 0;
            rate_reg <= 0;
            delta_reg <= 0;
            predicted_time <= 0;
            stepped_time <= 0;
            product <= 0;
            multiplicand <= 0;
            multiplier <= 0;
            count <= 0;
            dividend <= 0;
            distance_quotient <= 0;
            remainder_reg <= 0;
            divisor <= 0;
            error <= 0;
            result_seconds <= 0;
            result_nanoseconds <= 0;
            result_fraction <= 0;
            result_ns <= 0;
            result_media <= 0;
            result_media_overflow <= 0;
            result_distance_q32 <= 0;
            result_remainder <= 0;
        end else begin
            if (delay_count != 0) delay_count <= delay_count - 1'b1;
            case (state)
                IDLE: if (start) begin
                    delay_count <= 10'd511;
                    done <= 0;
                    error <= 0;
                    rate_reg <= rate_96k;
                    delta_reg <= req_delta_ns;
                    predicted_time <= {now_ns, fraction} + (112'(increment_q32) << 9);
                    result_fraction <= 0;
                    phase <= 0;
                    if (is_step) state <= STEP_ADD;
                    else begin
                        multiplicand <= 112'(req_seconds);
                        multiplier <= 30'd1000000000;
                        product <= 112'(req_nanoseconds); // seconds * 10^9 + ns
                        count <= 8'd30;
                        phase <= 3;
                        state <= MULTIPLY;
                    end
                end
                STEP_ADD: begin
                    stepped_time <= $signed({49'b0, predicted_time[111:32]}) + $signed({delta_reg[127], delta_reg});
                    result_fraction <= predicted_time[31:0];
                    state <= STEP_CHECK;
                end
                STEP_CHECK: begin
                    if (stepped_time < 0 || $unsigned(stepped_time) > 129'(MAX_NS)) begin
                        error <= 4'd3;
                        done <= 1;
                        state <= WAIT_RESULT;
                    end else begin
                        result_ns <= stepped_time[79:0];
                        dividend <= 128'($unsigned(stepped_time));
                        divisor <= 80'd1000000000;
                        remainder_reg <= 0;
                        count <= 8'd128;
                        phase <= 0;
                        state <= DIVIDE;
                    end
                end
                MULTIPLY: begin
                    product <= next_product;
                    multiplicand <= multiplicand << 1;
                    multiplier <= multiplier >> 1;
                    count <= count - 1'b1;
                    if (count == 1) begin
                        if (phase == 3) begin
                            result_ns <= 80'(next_product);
                            dividend <= 128'(next_product);
                            divisor <= 80'd1000000000;
                            phase <= 0;
                        end else if (phase == 1) begin
                            dividend <= 128'(next_product);
                            divisor <= 80'd1000000000;
                        end else begin
                            dividend <= 128'(next_product); // (q + 1) * m + 2
                            divisor <= 80'd3;
                        end
                        remainder_reg <= 0;
                        count <= 8'd128;
                        state <= DIVIDE;
                    end
                end
                DIVIDE: begin
                    remainder_reg <= next_remainder;
                    dividend <= next_dividend;
                    count <= count - 1'b1;
                    if (count == 1) begin
                        if (phase == 0) begin
                            result_seconds <= next_dividend[47:0];
                            result_nanoseconds <= next_remainder[31:0];
                            multiplicand <= 112'(result_ns);
                            multiplier <= rate_reg ? 30'd96000 : 30'd48000;
                            product <= 0;
                            count <= 8'd17;
                            phase <= 1;
                            state <= MULTIPLY;
                        end else if (phase == 1) begin
                            result_media_overflow <= next_dividend[127:64] != 0;
                            result_media <= next_dividend[127:64] != 0 ? 64'd0 : next_dividend[63:0];
                            // (q + 1) * m + 2 = m + 2 + q * m
                            multiplicand <= 112'(next_dividend);
                            multiplier <= rate_reg ? 30'd31250 : 30'd62500;
                            product <= rate_reg ? 112'd31252 : 112'd62502;
                            count <= 8'd16;
                            phase <= 2;
                            state <= MULTIPLY;
                        end else begin
                            distance_quotient <= next_dividend[15:0];
                            result_remainder <= next_remainder[1:0];
                            done <= 1;
                            state <= WAIT_RESULT;
                        end
                    end
                end
                WAIT_RESULT: begin
                    // Exact distance is at most one 48 kHz sample period
                    // (<2^16 ns); subtract modulo that width. It settles one
                    // clock after done, long before valid (edge 513).
                    result_distance_q32 <= {distance_quotient, 32'b0} - {result_ns[15:0], result_fraction};
                    if (consume) begin
                        done <= 0;
                        state <= IDLE;
                    end
                end
                default: state <= IDLE;
            endcase
        end
    end
endmodule

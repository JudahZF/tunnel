// Captures one PTP reading and adds a signed nanosecond offset.
// capture: latch the inputs on this edge. Two registered stages follow, so
// the result is valid from the third edge after capture until the next
// capture. The fraction is unchanged. |offset_ns| must stay below 10^9;
// callers use at most 2^17 ns.
// valid = time_valid at capture and the result is not before 0 s and not
// beyond the 48-bit seconds range.
module tunnel_mac_time_offset (
    input wire clk, rst, capture,
    input wire [47:0] seconds,
    input wire [31:0] nanoseconds, fraction,
    input wire [79:0] now_ns,
    input wire time_valid,
    input wire signed [31:0] offset_ns,
    output reg [47:0] out_seconds,
    output reg [31:0] out_nanoseconds, out_fraction,
    output reg [79:0] out_now_ns,
    output reg out_valid
);
    localparam signed [33:0] SECOND = 34'sd1000000000;
    reg [47:0] raw_seconds;
    reg [31:0] raw_nanoseconds, raw_fraction;
    reg [79:0] raw_now_ns;
    reg raw_valid;
    reg signed [31:0] raw_offset;
    // Stage 1: nanosecond sum and its second borrow/carry.
    reg signed [33:0] sum;
    reg borrow, carry, sum_valid;
    reg [47:0] sum_seconds;
    reg [31:0] sum_fraction;
    reg [80:0] now_sum;

    wire signed [33:0] next_sum = $signed({2'b00, raw_nanoseconds}) + 34'(raw_offset);
    wire [31:0] adjusted = 32'(borrow ? sum + SECOND : (carry ? sum - SECOND : sum));

    always @(posedge clk) begin
        if (rst) begin
            raw_seconds <= 0; raw_nanoseconds <= 0; raw_fraction <= 0; raw_now_ns <= 0;
            raw_valid <= 0; raw_offset <= 0;
            sum <= 0; borrow <= 0; carry <= 0; sum_valid <= 0; sum_seconds <= 0;
            sum_fraction <= 0; now_sum <= 0;
            out_seconds <= 0; out_nanoseconds <= 0; out_fraction <= 0; out_now_ns <= 0;
            out_valid <= 0;
        end else begin
            if (capture) begin
                raw_seconds <= seconds; raw_nanoseconds <= nanoseconds;
                raw_fraction <= fraction; raw_now_ns <= now_ns;
                raw_valid <= time_valid; raw_offset <= offset_ns;
            end
            sum <= next_sum;
            borrow <= next_sum < 0;
            carry <= next_sum >= SECOND;
            sum_valid <= raw_valid;
            sum_seconds <= raw_seconds;
            sum_fraction <= raw_fraction;
            now_sum <= $signed({1'b0, raw_now_ns}) + 81'(raw_offset);

            out_seconds <= borrow ? sum_seconds - 1'b1 : (carry ? sum_seconds + 1'b1 : sum_seconds);
            out_nanoseconds <= adjusted;
            out_fraction <= sum_fraction;
            out_now_ns <= now_sum[79:0];
            out_valid <= sum_valid && !now_sum[80] && !(borrow && sum_seconds == 0) &&
                !(carry && sum_seconds == 48'hffffffffffff);
        end
    end
endmodule

// Constant-time serial fixed-point frequency calculation. Command preparation
// runs while the live clock continues; the result changes it only on acceptance.
module tunnel_clock_frequency #(
    parameter integer REF_HZ = 125000000
) (
    input wire clk, rst, start, consume,
    input wire signed [63:0] frequency_ppt,
    output wire busy,
    output reg valid,
    output reg [63:0] increment_q32
);
    localparam [79:0] DENOMINATOR = 80'(REF_HZ) * 80'd1000000000000;
    localparam [1:0] IDLE = 0, MULTIPLY = 1, DIVIDE = 2;
    reg [1:0] state;
    reg [70:0] product, multiplicand;
    reg [29:0] multiplier;
    reg [7:0] count;
    reg [127:0] dividend;
    reg [79:0] remainder_reg;
    wire [70:0] next_product = product + (multiplier[0] ? multiplicand : 71'd0);
    wire [80:0] shifted_remainder = {remainder_reg, dividend[127]};
    wire [80:0] difference = shifted_remainder - {1'b0, DENOMINATOR};
    assign busy = state != IDLE;
    always @(posedge clk) begin
        if (rst) begin
            state <= IDLE;
            product <= 0;
            multiplicand <= 0;
            multiplier <= 0;
            count <= 0;
            dividend <= 0;
            remainder_reg <= 0;
            valid <= 0;
            increment_q32 <= 0;
        end else begin
            if (consume) valid <= 0;
            case (state)
                IDLE: if (start && !valid) begin
                    // Caller has checked ±500 ppm; the factor fits 40 bits.
                    multiplicand <= 71'($signed(64'sd1000000000000) + frequency_ppt);
                    multiplier <= 30'd1000000000;
                    product <= 0;
                    count <= 8'd30;
                    state <= MULTIPLY;
                end
                MULTIPLY: begin
                    product <= next_product;
                    multiplicand <= multiplicand << 1;
                    multiplier <= multiplier >> 1;
                    count <= count - 1'b1;
                    if (count == 1) begin
                        dividend <= (128'(next_product) << 32) + 128'(DENOMINATOR/2);
                        remainder_reg <= 0;
                        count <= 8'd128;
                        state <= DIVIDE;
                    end
                end
                DIVIDE: begin
                    remainder_reg <= difference[80] ? shifted_remainder[79:0] : difference[79:0];
                    dividend <= {dividend[126:0], !difference[80]};
                    count <= count - 1'b1;
                    if (count == 1) begin
                        increment_q32 <= {dividend[62:0], !difference[80]};
                        valid <= 1;
                        state <= IDLE;
                    end
                end
                default: state <= IDLE;
            endcase
        end
    end
endmodule

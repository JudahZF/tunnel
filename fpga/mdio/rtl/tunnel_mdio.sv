// IEEE 802.3 Clause 22 MDIO master with the DP83867 extended register access
// (REGCR 0x0D / ADDAR 0x0E, DEVAD 31), PHY reset outputs and PHY interrupt
// inputs, behind AXI4-Lite. All ports are synchronous to clk except mdio_i
// and phy_int_n (two-flop synchronizers). rst is synchronous and must come
// from a register. See ../README.md for the register map and timing.
module tunnel_mdio #(
    parameter integer CLK_HZ = 125000000,
    parameter integer PHYS = 2
) (
    input wire clk, rst,

    input wire [11:0] s_axi_awaddr,
    input wire s_axi_awvalid,
    output wire s_axi_awready,
    input wire [31:0] s_axi_wdata,
    input wire [3:0] s_axi_wstrb,
    input wire s_axi_wvalid,
    output wire s_axi_wready,
    output reg [1:0] s_axi_bresp,
    output reg s_axi_bvalid,
    input wire s_axi_bready,
    input wire [11:0] s_axi_araddr,
    input wire s_axi_arvalid,
    output wire s_axi_arready,
    output reg [31:0] s_axi_rdata,
    output reg [1:0] s_axi_rresp,
    output reg s_axi_rvalid,
    input wire s_axi_rready,

    // MDIO pad: connect to an IOBUF (T=1 releases the line; the board pulls it up).
    output reg mdc,
    output reg mdio_o,
    output reg mdio_t,
    input wire mdio_i,

    output wire [PHYS-1:0] phy_reset_n,
    input wire [PHYS-1:0] phy_int_n
);
    // MDC = CLK_HZ / (2 * divider). The DP83867 allows up to 25 MHz
    // (SNLS484J section 6.8, T4); the reset value gives at most 2.5 MHz.
    // The divider is at least 2: the engine changes MDIO one cycle after
    // MDC falls and samples it one cycle before MDC rises.
    localparam integer DIVIDER_FAST = (CLK_HZ + 2 * 25000000 - 1) / (2 * 25000000);
    localparam integer DIVIDER_MIN = DIVIDER_FAST < 2 ? 2 : DIVIDER_FAST;
    localparam integer DIVIDER_DEFAULT = (CLK_HZ + 2 * 2500000 - 1) / (2 * 2500000);
    localparam integer DIVIDER_MAX = 1023;
    localparam [1:0] OKAY = 2'b00, SLVERR = 2'b10;
    localparam [1:0] OP_READ = 2'd0, OP_EXT_READ = 2'd2;
    localparam [4:0] REGCR = 5'h0d, ADDAR = 5'h0e;
    generate
        if (PHYS < 1 || PHYS > 8 || DIVIDER_DEFAULT < DIVIDER_MIN || DIVIDER_DEFAULT > DIVIDER_MAX)
        begin : bad_parameters
            TUNNEL_MDIO_UNSUPPORTED_PARAMETERS invalid_parameters();
        end
    endgenerate

    // ---- Configuration and status ----
    reg [9:0] divider;
    reg [PHYS-1:0] phy_reset;
    reg [15:0] ext_address, result;
    reg busy, done, no_response;
    assign phy_reset_n = ~phy_reset;
    (* ASYNC_REG = "TRUE" *) reg mdio_meta, mdio_sync;
    (* ASYNC_REG = "TRUE" *) reg [PHYS-1:0] int_meta, int_sync;
    wire [PHYS-1:0] int_asserted = ~int_sync;
    wire [7:0] interrupts = 8'(int_asserted);
    always @(posedge clk) begin
        mdio_meta <= mdio_i;
        mdio_sync <= mdio_meta;
        int_meta <= phy_int_n;
        int_sync <= int_meta;
    end

    // ---- Frame engine ----
    // One frame is 32 preamble ones, ST, OP, PHYAD, REGAD, TA, 16 data bits
    // and one idle bit: 65 bit times. The master changes MDIO when MDC
    // falls (start of a bit) and samples it on the last clk cycle before MDC
    // rises, when the PHY's bit is stable (it changes 0..10 ns after the
    // previous rising edge).
    reg [64:0] tx_bits, drive_bits;
    reg [6:0] bit_index;
    reg [9:0] phase;
    reg [1:0] frame, last_frame;
    reg read_op, extended;
    reg [4:0] op_phy, op_reg;
    reg [15:0] op_data, rx_shift;
    reg ta_seen_high;

    function automatic [129:0] frame_bits(input read, input [4:0] phy, input [4:0] register,
                                          input [15:0] data);
        frame_bits = {32'hffffffff, 2'b01, read ? 2'b10 : 2'b01, phy, register,
                      read ? 2'b11 : 2'b10, read ? 16'hffff : data, 1'b1,
                      32'hffffffff, 2'b11, 2'b11, 5'h1f, 5'h1f,
                      read ? 2'b00 : 2'b11, read ? 16'h0000 : 16'hffff, 1'b0};
    endfunction

    // Frame n of an operation: an extended access is REGCR = 0x001F
    // (address), ADDAR = address, REGCR = 0x401F (data, no increment), then
    // the read or write of ADDAR (SNLS484J section 7.4.2.1).
    function automatic [129:0] op_frame(input [1:0] n, input is_extended, input is_read,
                                        input [4:0] phy, input [4:0] register, input [15:0] address,
                                        input [15:0] data);
        if (!is_extended) op_frame = frame_bits(is_read, phy, register, data);
        else case (n)
            2'd0: op_frame = frame_bits(1'b0, phy, REGCR, 16'h001f);
            2'd1: op_frame = frame_bits(1'b0, phy, ADDAR, address);
            2'd2: op_frame = frame_bits(1'b0, phy, REGCR, 16'h401f);
            default: op_frame = frame_bits(is_read, phy, ADDAR, data);
        endcase
    endfunction

    wire bit_end = mdc && phase == divider - 1'b1;
    wire sample_now = !mdc && phase == divider - 1'b1;
    wire is_last_frame = frame == last_frame;
    wire start_command;
    wire [27:0] command_word;

    always @(posedge clk) begin
        if (rst) begin
            busy <= 0; done <= 0; no_response <= 0; result <= 0;
            mdc <= 0; mdio_o <= 1; mdio_t <= 1;
            tx_bits <= 0; drive_bits <= 0; bit_index <= 0; phase <= 0; frame <= 0; last_frame <= 0;
            read_op <= 0; extended <= 0; op_phy <= 0; op_reg <= 0; op_data <= 0; rx_shift <= 0;
            ta_seen_high <= 0;
        end else if (start_command) begin
            busy <= 1;
            done <= 0;
            no_response <= 0;
            result <= 0;
            read_op <= command_word[27:26] == OP_READ || command_word[27:26] == OP_EXT_READ;
            extended <= command_word[27];
            op_phy <= command_word[25:21];
            op_reg <= command_word[20:16];
            op_data <= command_word[15:0];
            frame <= 0;
            last_frame <= command_word[27] ? 2'd3 : 2'd0;
            {tx_bits, drive_bits} <= op_frame(2'd0, command_word[27],
                command_word[27:26] == OP_READ || command_word[27:26] == OP_EXT_READ,
                command_word[25:21], command_word[20:16], ext_address, command_word[15:0]);
            bit_index <= 0;
            phase <= 0;
            mdc <= 0;
            ta_seen_high <= 0;
            mdio_o <= 1;
            mdio_t <= 0;
        end else if (busy) begin
            phase <= phase + 1'b1;
            if (phase == 0 && !mdc) begin
                mdio_o <= tx_bits[64];
                mdio_t <= !drive_bits[64];
            end
            if (sample_now && read_op && is_last_frame) begin
                if (bit_index == 7'd47) ta_seen_high <= mdio_sync;
                if (bit_index >= 7'd48 && bit_index <= 7'd63) rx_shift <= {rx_shift[14:0], mdio_sync};
            end
            if (sample_now) begin
                mdc <= 1;
                phase <= 0;
            end
            if (bit_end) begin
                mdc <= 0;
                phase <= 0;
                tx_bits <= {tx_bits[63:0], 1'b1};
                drive_bits <= {drive_bits[63:0], 1'b0};
                bit_index <= bit_index + 1'b1;
                if (bit_index == 7'd64) begin
                    bit_index <= 0;
                    if (is_last_frame) begin
                        busy <= 0;
                        done <= 1;
                        mdio_t <= 1;
                        if (read_op) begin
                            no_response <= ta_seen_high;
                            result <= rx_shift;
                        end
                    end else begin
                        frame <= frame + 1'b1;
                        {tx_bits, drive_bits} <= op_frame(frame + 1'b1, extended, read_op,
                                                          op_phy, op_reg, ext_address, op_data);
                    end
                end
            end
        end
    end

    // ---- AXI4-Lite: one write and one read outstanding; full-word writes only ----
    reg aw_full, w_full;
    reg [11:0] aw_addr;
    reg [31:0] w_data;
    reg [3:0] w_strb;
    reg write_allowed;
    reg [31:0] read_data;
    reg [1:0] read_resp;
    assign s_axi_awready = !rst && !aw_full && !s_axi_bvalid;
    assign s_axi_wready = !rst && !w_full && !s_axi_bvalid;
    assign s_axi_arready = !rst && !s_axi_rvalid && !aw_full && !w_full;
    wire write_now = aw_full && w_full && !s_axi_bvalid;
    assign start_command = write_now && write_allowed && aw_addr == 12'h018;
    assign command_word = w_data[27:0];

    always @* begin
        write_allowed = 0;
        if (w_strb == 4'hf) begin
            case (aw_addr)
                12'h00c: write_allowed = !busy && w_data[31:10] == 0 &&
                    w_data[9:0] >= 10'(DIVIDER_MIN);
                12'h010: write_allowed = (w_data >> PHYS) == 0;
                12'h018: write_allowed = !busy && w_data[31:28] == 0 &&
                    (!w_data[27] || w_data[20:16] == 0);
                12'h01c: write_allowed = !busy && w_data[31:16] == 0;
                default: write_allowed = 0;
            endcase
        end
    end

    always @* begin
        read_resp = OKAY;
        read_data = 0;
        case (s_axi_araddr)
            12'h000: read_data = 32'h544d4449; // "TMDI"
            12'h004: read_data = 32'h00010000; // ABI 1.0
            12'h008: read_data = {16'(PHYS), 16'(DIVIDER_MIN)};
            12'h00c: read_data = {22'd0, divider};
            12'h010: read_data = 32'(phy_reset);
            12'h014: read_data = {16'd0, interrupts, 5'd0, no_response, done, busy};
            12'h01c: read_data = {16'd0, ext_address};
            12'h020: read_data = {16'd0, result};
            default: read_resp = SLVERR;
        endcase
    end

    always @(posedge clk) begin
        if (rst) begin
            aw_full <= 0; w_full <= 0; aw_addr <= 0; w_data <= 0; w_strb <= 0;
            s_axi_bvalid <= 0; s_axi_bresp <= OKAY;
            s_axi_rvalid <= 0; s_axi_rresp <= OKAY; s_axi_rdata <= 0;
            divider <= 10'(DIVIDER_DEFAULT);
            phy_reset <= {PHYS{1'b1}};
            ext_address <= 0;
        end else begin
            if (s_axi_awvalid && s_axi_awready) begin
                aw_full <= 1;
                aw_addr <= s_axi_awaddr;
            end
            if (s_axi_wvalid && s_axi_wready) begin
                w_full <= 1;
                w_data <= s_axi_wdata;
                w_strb <= s_axi_wstrb;
            end
            if (s_axi_bvalid && s_axi_bready) s_axi_bvalid <= 0;
            if (write_now) begin
                aw_full <= 0;
                w_full <= 0;
                s_axi_bvalid <= 1;
                s_axi_bresp <= write_allowed ? OKAY : SLVERR;
                if (write_allowed) begin
                    case (aw_addr)
                        12'h00c: divider <= w_data[9:0];
                        12'h010: phy_reset <= w_data[PHYS-1:0];
                        12'h01c: ext_address <= w_data[15:0];
                        default: begin end // 0x018 starts the command through start_command
                    endcase
                end
            end
            if (s_axi_rvalid && s_axi_rready) s_axi_rvalid <= 0;
            if (s_axi_arvalid && s_axi_arready) begin
                s_axi_rvalid <= 1;
                s_axi_rdata <= read_data;
                s_axi_rresp <= read_resp;
            end
        end
    end

    `ifdef VERILATOR
    always @(posedge clk) begin
        if (!rst && busy) assert (divider >= 10'(DIVIDER_MIN));
    end
    `endif
endmodule

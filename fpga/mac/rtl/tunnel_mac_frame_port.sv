// PS frame port for tunnel_mac: whole non-media frames between the MAC
// streams and two 1536-byte AXI4-Lite register windows, without DMA. It holds
// one RX frame and one TX frame. Frame indices count from rst and equal the
// MAC timestamp cookies when both share rst. All ports are synchronous to
// clk. See ../README.md ("PS frame port") for the register map.
module tunnel_mac_frame_port (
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

    // From tunnel_mac m_axis_rx.
    input wire s_axis_rx_tvalid,
    output wire s_axis_rx_tready,
    input wire [7:0] s_axis_rx_tdata,
    input wire s_axis_rx_tlast,
    // To tunnel_mac s_axis_tx.
    output reg m_axis_tx_tvalid,
    input wire m_axis_tx_tready,
    output reg [7:0] m_axis_tx_tdata,
    output reg m_axis_tx_tlast,

    input wire mac_irq,
    output wire irq
);
    localparam [1:0] OKAY = 2'b00, SLVERR = 2'b10;
    localparam [10:0] WINDOW = 11'd1536;
    localparam [11:0] RX_BASE = 12'h400, TX_BASE = 12'ha00;

    // ---- AXI4-Lite front: one write and one read outstanding ----
    reg aw_full, w_full;
    reg [11:0] aw_addr;
    reg [31:0] w_data;
    reg [3:0] w_strb;
    reg write_allowed;
    reg [31:0] read_data;
    reg [1:0] read_resp;
    reg r_pending, r_window;
    reg [31:0] r_data;
    reg [1:0] r_resp;
    assign s_axi_awready = !rst && !aw_full && !s_axi_bvalid;
    assign s_axi_wready = !rst && !w_full && !s_axi_bvalid;
    assign s_axi_arready = !rst && !s_axi_rvalid && !r_pending && !aw_full && !w_full;
    wire write_now = aw_full && w_full && !s_axi_bvalid;
    wire write_ok = write_now && write_allowed;
    wire [8:0] tx_word_index = 9'((aw_addr - TX_BASE) >> 2);
    wire [8:0] rx_word_index = 9'((s_axi_araddr - RX_BASE) >> 2);
    wire tx_window_write = aw_addr >= TX_BASE && aw_addr[1:0] == 0;
    wire rx_window_read = s_axi_araddr >= RX_BASE && s_axi_araddr < TX_BASE && s_axi_araddr[1:0] == 0;

    // ---- Receive: one frame, stored as it arrives ----
    reg [31:0] rx_ram [0:383];
    reg [31:0] rx_rdata;
    reg rx_held, rx_too_long;
    reg [10:0] rx_count, rx_length;
    reg [31:0] rx_index, rx_dropped;
    reg [23:0] rx_assembly;
    reg [1:0] control;
    assign s_axis_rx_tready = !rst && !rx_held;
    wire rx_take = s_axis_rx_tvalid && s_axis_rx_tready;
    wire [31:0] rx_word = {8'd0, rx_assembly} | (32'(s_axis_rx_tdata) << (8 * rx_count[1:0]));
    wire rx_release = write_ok && aw_addr == 12'h018;
    always @(posedge clk) begin
        if (rx_take && rx_count < WINDOW) rx_ram[rx_count[10:2]] <= rx_word;
        rx_rdata <= rx_ram[rx_word_index];
    end

    // ---- Transmit: one frame, sent after TX_SEND ----
    reg [31:0] tx_ram [0:383];
    reg [31:0] tx_rdata;
    reg [8:0] tx_rdata_word;
    reg tx_rdata_fresh, tx_busy;
    reg [10:0] tx_pos, tx_length;
    reg [31:0] tx_index;
    wire tx_write = write_ok && tx_window_write;
    wire tx_send = write_ok && aw_addr == 12'h01c;
    wire tx_have = tx_rdata_fresh && tx_rdata_word == tx_pos[10:2];
    wire tx_load = tx_busy && tx_pos != tx_length && tx_have && (!m_axis_tx_tvalid || m_axis_tx_tready);
    always @(posedge clk) begin
        if (tx_write) tx_ram[tx_word_index] <= w_data;
        tx_rdata <= tx_ram[tx_pos[10:2]];
        tx_rdata_word <= tx_pos[10:2];
        tx_rdata_fresh <= !tx_write;
    end

    assign irq = (control[0] && rx_held) || (control[1] && mac_irq);

    always @* begin
        write_allowed = 0;
        if (w_strb == 4'hf) begin
            if (aw_addr >= TX_BASE) write_allowed = tx_window_write && !tx_busy;
            else case (aw_addr)
                12'h008: write_allowed = w_data[31:2] == 0;
                12'h018: write_allowed = w_data == 32'd1 && rx_held;
                12'h01c: write_allowed = !tx_busy && w_data >= 32'd14 && w_data <= 32'd1518;
                default: write_allowed = 0;
            endcase
        end
    end

    always @* begin
        read_resp = OKAY;
        read_data = 0;
        if (rx_window_read) read_data = 0;  // from rx_rdata, one cycle later
        else case (s_axi_araddr)
            12'h000: read_data = 32'h544d4650; // "TMFP"
            12'h004: read_data = 32'h00010000; // ABI 1.0
            12'h008: read_data = {30'd0, control};
            12'h00c: read_data = {29'd0, mac_irq, tx_busy, rx_held};
            12'h010: read_data = rx_held ? {21'd0, rx_length} : 32'd0;
            12'h014: read_data = rx_index;
            12'h020: read_data = tx_index;
            12'h024: read_data = rx_dropped;
            default: read_resp = SLVERR;
        endcase
    end

    always @(posedge clk) begin
        if (rst) begin
            aw_full <= 0; w_full <= 0; aw_addr <= 0; w_data <= 0; w_strb <= 0;
            s_axi_bvalid <= 0; s_axi_bresp <= OKAY;
            s_axi_rvalid <= 0; s_axi_rresp <= OKAY; s_axi_rdata <= 0;
            r_pending <= 0; r_window <= 0; r_data <= 0; r_resp <= OKAY;
            control <= 0;
            rx_held <= 0; rx_too_long <= 0; rx_count <= 0; rx_length <= 0; rx_index <= 0;
            rx_dropped <= 0; rx_assembly <= 0;
            tx_busy <= 0; tx_pos <= 0; tx_length <= 0; tx_index <= 0;
            m_axis_tx_tvalid <= 0; m_axis_tx_tdata <= 0; m_axis_tx_tlast <= 0;
        end else begin
            // AXI write channel.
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
                if (write_allowed && aw_addr == 12'h008) control <= w_data[1:0];
            end
            // AXI read channel: the window word comes from the RAM register.
            if (s_axi_rvalid && s_axi_rready) s_axi_rvalid <= 0;
            if (s_axi_arvalid && s_axi_arready) begin
                r_pending <= 1;
                r_window <= rx_window_read;
                r_data <= read_data;
                r_resp <= read_resp;
            end
            if (r_pending) begin
                r_pending <= 0;
                s_axi_rvalid <= 1;
                s_axi_rdata <= r_window ? rx_rdata : r_data;
                s_axi_rresp <= r_resp;
            end

            // Receive. A frame longer than the window (the MAC never sends
            // one) is dropped and still takes its index.
            if (rx_take) begin
                rx_assembly <= rx_count[1:0] == 2'd3 ? 24'd0 : rx_word[23:0];
                if (rx_count == WINDOW) rx_too_long <= 1;
                else rx_count <= rx_count + 1'b1;
                if (s_axis_rx_tlast) begin
                    rx_assembly <= 0;
                    rx_count <= 0;
                    rx_too_long <= 0;
                    if (rx_too_long || rx_count == WINDOW) begin
                        rx_dropped <= rx_dropped + 1'b1;
                        rx_index <= rx_index + 1'b1;
                    end else begin
                        rx_held <= 1;
                        rx_length <= rx_count + 1'b1;
                    end
                end
            end
            if (rx_release) begin
                rx_held <= 0;
                rx_index <= rx_index + 1'b1;
            end

            // Transmit.
            if (tx_send) begin
                tx_busy <= 1;
                tx_length <= w_data[10:0];
                tx_pos <= 0;
            end
            if (tx_load) begin
                m_axis_tx_tvalid <= 1;
                m_axis_tx_tdata <= tx_rdata[8 * tx_pos[1:0] +: 8];
                m_axis_tx_tlast <= tx_pos + 1'b1 == tx_length;
                tx_pos <= tx_pos + 1'b1;
            end else if (m_axis_tx_tready) m_axis_tx_tvalid <= 0;
            if (m_axis_tx_tvalid && m_axis_tx_tready && m_axis_tx_tlast) begin
                tx_busy <= 0;
                tx_pos <= 0;
                tx_index <= tx_index + 1'b1;
            end
        end
    end

    `ifdef VERILATOR
    always @(posedge clk) begin
        if (!rst && rx_take) assert (rx_count < WINDOW);
    end
    `endif
endmodule

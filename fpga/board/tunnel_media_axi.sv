// PS-controlled media test adapter. See README.md for the register ABI.
module tunnel_media_axi #(
    parameter integer CHANNELS = 2,
    parameter integer PACKET_SAMPLES = 3,
    parameter integer LATENCY_SAMPLES = 16,
    parameter integer RATE_HZ = 96000,
    parameter integer RING_SLOTS = 16
) (
    (* X_INTERFACE_INFO = "xilinx.com:signal:clock:1.0 clk CLK",
       X_INTERFACE_PARAMETER = "ASSOCIATED_BUSIF S_AXI, ASSOCIATED_RESET aresetn" *)
    input logic clk,
    (* X_INTERFACE_INFO = "xilinx.com:signal:reset:1.0 aresetn RST",
       X_INTERFACE_PARAMETER = "POLARITY ACTIVE_LOW" *)
    input logic aresetn,
    input logic [11:0] s_axi_awaddr,
    // Protection is enforced by the PS interconnect; keep the standard AXI port.
    /* verilator lint_off UNUSEDSIGNAL */
    input logic [2:0] s_axi_awprot,
    /* verilator lint_on UNUSEDSIGNAL */
    input logic s_axi_awvalid,
    output logic s_axi_awready,
    input logic [31:0] s_axi_wdata,
    input logic [3:0] s_axi_wstrb,
    input logic s_axi_wvalid,
    output logic s_axi_wready,
    output logic [1:0] s_axi_bresp,
    output logic s_axi_bvalid,
    input logic s_axi_bready,
    input logic [11:0] s_axi_araddr,
    /* verilator lint_off UNUSEDSIGNAL */
    input logic [2:0] s_axi_arprot,
    /* verilator lint_on UNUSEDSIGNAL */
    input logic s_axi_arvalid,
    output logic s_axi_arready,
    output logic [31:0] s_axi_rdata,
    output logic [1:0] s_axi_rresp,
    output logic s_axi_rvalid,
    input logic s_axi_rready
);
    localparam logic [1:0] OKAY = 2'b00, SLVERR = 2'b10;
    logic aw_full, w_full;
    logic [11:0] aw_addr;
    logic [31:0] w_data;
    logic [3:0] w_strb;
    logic core_reset;
    logic time_valid;
    logic [63:0] now_ns, time_stage;
    logic [31:0] cfg_flow_stage;
    logic [31:0] cfg_gen_stage;
    logic [63:0] cfg_activate_stage;
    logic cfg_valid, cfg_ready, cfg_error, cfg_error_sticky;
    logic [31:0] cfg_flow_id;
    logic [15:0] cfg_generation;
    logic [63:0] cfg_activate;
    logic [63:0] rx_arrival_stage;
    logic [31:0] rx_meta_stage;
    logic rx_valid, rx_ready, rx_last, rx_path, rx_frame_ok, rx_packet_active;
    logic [7:0] rx_data;
    logic [63:0] rx_arrival_ns;
    logic [63:0] present_stage, present_time;
    logic present_valid, present_ready;
    logic [31:0] source_data_stage, source_meta_stage;
    logic [63:0] source_time_stage;
    logic tx_sample_valid, tx_sample_ready, tx_sample_last;
    logic signed [23:0] tx_sample_data;
    logic [15:0] tx_sample_channel;
    logic [63:0] tx_sample_time;
    logic sample_valid, sample_ready, sample_last, sample_missing;
    logic signed [23:0] sample_data;
    logic [15:0] sample_channel;
    logic [63:0] sample_time;
    logic capture_full, capture_last, capture_missing;
    logic signed [23:0] capture_data;
    logic [15:0] capture_channel;
    logic [63:0] capture_time;
    logic tx_valid, tx_ready, tx_last;
    logic [7:0] tx_data;
    logic output_full, output_last;
    logic [7:0] output_data;
    logic [31:0] received_count, duplicate_count, late_count, lost_count;
    logic [31:0] invalid_count, unknown_flow_count, wrong_generation_count;
    logic [31:0] path_mismatch_count, tx_error_count;
    logic [31:0] write_error_count, cfg_complete_count, cfg_error_count;
    logic [31:0] snapshot_seq;
    logic [63:0] snapshot_now;
    logic [31:0] snapshot_counts [0:11];
    logic [31:0] read_data;
    logic [1:0] read_resp;
    logic write_allowed;
    integer i;

    // One outstanding read and one independently collected AW/W transaction.
    assign s_axi_awready = aresetn && !aw_full && !s_axi_bvalid;
    assign s_axi_wready = aresetn && !w_full && !s_axi_bvalid;
    assign s_axi_arready = aresetn && !s_axi_rvalid;
    assign sample_ready = aresetn && !core_reset && !capture_full;
    assign tx_ready = aresetn && !core_reset && !output_full;

    function automatic logic [31:0] merge_bytes(
        input logic [31:0] old_value, new_value, input logic [3:0] strobe
    );
        for (integer b = 0; b < 4; b = b + 1)
            merge_bytes[b*8 +: 8] = strobe[b] ? new_value[b*8 +: 8] : old_value[b*8 +: 8];
    endfunction

    // Validate before changing state. Commands require all four byte strobes.
    always_comb begin
        write_allowed = 1'b0;
        case (aw_addr)
            12'h030, 12'h034, 12'h040, 12'h044, 12'h048, 12'h04c,
            12'h060, 12'h064, 12'h068, 12'h070, 12'h074,
            12'h080, 12'h084, 12'h088, 12'h08c: write_allowed = 1'b1;
            12'h010, 12'h014, 12'h0c0:
                write_allowed = w_strb == 4'hf && w_data == 32'd1;
            12'h038: write_allowed = w_strb == 4'hf && w_data <= 32'd1;
            12'h050: write_allowed = w_strb == 4'hf && w_data == 32'd1 && !cfg_valid
                                     && cfg_gen_stage[31:16] == 0;
            12'h06c: write_allowed = w_strb == 4'hf && w_data[31:9] == 0 && !rx_valid
                                     && (rx_packet_active || rx_meta_stage[31:2] == 0);
            12'h078: write_allowed = w_strb == 4'hf && w_data == 32'd1 && !present_valid;
            12'h090: write_allowed = w_strb == 4'hf && w_data == 32'd1 && !tx_sample_valid
                                     && source_meta_stage[31:17] == 0
                                     && source_data_stage[31:24] == 0;
            12'h0b0: write_allowed = w_strb == 4'hf && w_data == 32'd1 && capture_full;
            12'h0bc: write_allowed = w_strb == 4'hf && w_data == 32'd1 && output_full;
            default: write_allowed = 1'b0;
        endcase
    end

    always_comb begin
        read_resp = OKAY;
        read_data = 0;
        case (s_axi_araddr)
            12'h000: read_data = 32'h544d4531; // TME1
            12'h004: read_data = 32'h00010000;
            12'h008: read_data = 32'h0000001f;
            12'h00c: read_data = {23'd0, rx_packet_active, cfg_error_sticky, time_valid,
                                 output_full, capture_full, tx_sample_valid,
                                 present_valid, rx_valid, cfg_valid};
            12'h018: read_data = CHANNELS;
            12'h01c: read_data = PACKET_SAMPLES;
            12'h020: read_data = LATENCY_SAMPLES;
            12'h024: read_data = RATE_HZ;
            12'h028: read_data = RING_SLOTS;
            12'h030: read_data = time_stage[31:0];
            12'h034: read_data = time_stage[63:32];
            12'h040: read_data = cfg_flow_stage;
            12'h044: read_data = cfg_gen_stage;
            12'h048: read_data = cfg_activate_stage[31:0];
            12'h04c: read_data = cfg_activate_stage[63:32];
            12'h060: read_data = rx_arrival_stage[31:0];
            12'h064: read_data = rx_arrival_stage[63:32];
            12'h068: read_data = rx_meta_stage;
            12'h070: read_data = present_stage[31:0];
            12'h074: read_data = present_stage[63:32];
            12'h080: read_data = source_data_stage;
            12'h084: read_data = source_meta_stage;
            12'h088: read_data = source_time_stage[31:0];
            12'h08c: read_data = source_time_stage[63:32];
            12'h0a0: read_data = {{8{capture_data[23]}}, capture_data};
            12'h0a4: read_data = {14'd0, capture_missing, capture_last, capture_channel};
            12'h0a8: read_data = capture_time[31:0];
            12'h0ac: read_data = capture_time[63:32];
            12'h0b8: read_data = {23'd0, output_last, output_data};
            12'h0c4: read_data = snapshot_seq;
            12'h0c8: read_data = snapshot_now[31:0];
            12'h0cc: read_data = snapshot_now[63:32];
            12'h100: read_data = snapshot_counts[0];
            12'h104: read_data = snapshot_counts[1];
            12'h108: read_data = snapshot_counts[2];
            12'h10c: read_data = snapshot_counts[3];
            12'h110: read_data = snapshot_counts[4];
            12'h114: read_data = snapshot_counts[5];
            12'h118: read_data = snapshot_counts[6];
            12'h11c: read_data = snapshot_counts[7];
            12'h120: read_data = snapshot_counts[8];
            12'h124: read_data = snapshot_counts[9];
            12'h128: read_data = snapshot_counts[10];
            12'h12c: read_data = snapshot_counts[11];
            default: read_resp = SLVERR;
        endcase
    end

    always_ff @(posedge clk) begin
        if (!aresetn) begin
            aw_full <= 0;
            w_full <= 0;
            aw_addr <= 0;
            w_data <= 0;
            w_strb <= 0;
            s_axi_bvalid <= 0;
            s_axi_bresp <= OKAY;
            s_axi_rvalid <= 0;
            s_axi_rdata <= 0;
            s_axi_rresp <= OKAY;
            core_reset <= 0;
        end else begin
            core_reset <= 0;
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
            if (aw_full && w_full && !s_axi_bvalid) begin
                aw_full <= 0;
                w_full <= 0;
                s_axi_bvalid <= 1;
                s_axi_bresp <= write_allowed ? OKAY : SLVERR;
                if (write_allowed && aw_addr == 12'h010) core_reset <= 1;
            end
            if (s_axi_rvalid && s_axi_rready) s_axi_rvalid <= 0;
            if (s_axi_arvalid && s_axi_arready) begin
                s_axi_rvalid <= 1;
                s_axi_rdata <= read_data;
                s_axi_rresp <= read_resp;
            end
        end
    end

    // A software reset flushes media/staging/counters while keeping AXI responses intact.
    always_ff @(posedge clk) begin
        if (!aresetn || core_reset) begin
            time_valid <= 0;
            now_ns <= 0;
            time_stage <= 0;
            cfg_flow_stage <= 0;
            cfg_gen_stage <= 0;
            cfg_activate_stage <= 0;
            cfg_valid <= 0;
            cfg_flow_id <= 0;
            cfg_generation <= 0;
            cfg_activate <= 0;
            cfg_error_sticky <= 0;
            rx_arrival_stage <= 0;
            rx_meta_stage <= 0;
            rx_valid <= 0;
            rx_data <= 0;
            rx_last <= 0;
            rx_path <= 0;
            rx_frame_ok <= 0;
            rx_arrival_ns <= 0;
            rx_packet_active <= 0;
            present_stage <= 0;
            present_time <= 0;
            present_valid <= 0;
            source_data_stage <= 0;
            source_meta_stage <= 0;
            source_time_stage <= 0;
            tx_sample_valid <= 0;
            tx_sample_data <= 0;
            tx_sample_channel <= 0;
            tx_sample_time <= 0;
            tx_sample_last <= 0;
            capture_full <= 0;
            capture_data <= 0;
            capture_channel <= 0;
            capture_time <= 0;
            capture_last <= 0;
            capture_missing <= 0;
            output_full <= 0;
            output_data <= 0;
            output_last <= 0;
            snapshot_seq <= 0;
            snapshot_now <= 0;
            write_error_count <= 0;
            cfg_complete_count <= 0;
            cfg_error_count <= 0;
            for (i = 0; i < 12; i = i + 1) snapshot_counts[i] <= 0;
        end else begin
            if (cfg_valid && cfg_ready) begin
                cfg_valid <= 0;
                cfg_complete_count <= cfg_complete_count + 1;
            end
            if (cfg_error) begin
                cfg_error_sticky <= 1;
                cfg_error_count <= cfg_error_count + 1;
            end
            if (rx_valid && rx_ready) begin
                rx_valid <= 0;
                if (rx_last) rx_packet_active <= 0;
            end
            if (present_valid && present_ready) present_valid <= 0;
            if (tx_sample_valid && tx_sample_ready) tx_sample_valid <= 0;
            if (sample_valid && sample_ready) begin
                capture_full <= 1;
                capture_data <= sample_data;
                capture_channel <= sample_channel;
                capture_time <= sample_time;
                capture_last <= sample_last;
                capture_missing <= sample_missing;
            end
            if (tx_valid && tx_ready) begin
                output_full <= 1;
                output_data <= tx_data;
                output_last <= tx_last;
            end
            if (aw_full && w_full && !s_axi_bvalid) begin
                if (!write_allowed) write_error_count <= write_error_count + 1;
                else case (aw_addr)
                    12'h014: cfg_error_sticky <= cfg_error;
                    12'h030: time_stage[31:0] <= merge_bytes(time_stage[31:0], w_data, w_strb);
                    12'h034: time_stage[63:32] <= merge_bytes(time_stage[63:32], w_data, w_strb);
                    12'h038: begin now_ns <= time_stage; time_valid <= w_data[0]; end
                    12'h040: cfg_flow_stage <= merge_bytes(cfg_flow_stage, w_data, w_strb);
                    12'h044: cfg_gen_stage <= merge_bytes(cfg_gen_stage, w_data, w_strb);
                    12'h048: cfg_activate_stage[31:0] <= merge_bytes(cfg_activate_stage[31:0], w_data, w_strb);
                    12'h04c: cfg_activate_stage[63:32] <= merge_bytes(cfg_activate_stage[63:32], w_data, w_strb);
                    12'h050: begin
                        cfg_valid <= 1;
                        cfg_flow_id <= cfg_flow_stage;
                        cfg_generation <= cfg_gen_stage[15:0];
                        cfg_activate <= cfg_activate_stage;
                    end
                    12'h060: rx_arrival_stage[31:0] <= merge_bytes(rx_arrival_stage[31:0], w_data, w_strb);
                    12'h064: rx_arrival_stage[63:32] <= merge_bytes(rx_arrival_stage[63:32], w_data, w_strb);
                    12'h068: rx_meta_stage <= merge_bytes(rx_meta_stage, w_data, w_strb);
                    12'h06c: begin
                        rx_valid <= 1;
                        rx_data <= w_data[7:0];
                        rx_last <= w_data[8];
                        rx_packet_active <= 1;
                        if (!rx_packet_active) begin
                            rx_path <= rx_meta_stage[0];
                            rx_frame_ok <= rx_meta_stage[1];
                            rx_arrival_ns <= rx_arrival_stage;
                        end
                    end
                    12'h070: present_stage[31:0] <= merge_bytes(present_stage[31:0], w_data, w_strb);
                    12'h074: present_stage[63:32] <= merge_bytes(present_stage[63:32], w_data, w_strb);
                    12'h078: begin present_valid <= 1; present_time <= present_stage; end
                    12'h080: source_data_stage <= merge_bytes(source_data_stage, w_data, w_strb);
                    12'h084: source_meta_stage <= merge_bytes(source_meta_stage, w_data, w_strb);
                    12'h088: source_time_stage[31:0] <= merge_bytes(source_time_stage[31:0], w_data, w_strb);
                    12'h08c: source_time_stage[63:32] <= merge_bytes(source_time_stage[63:32], w_data, w_strb);
                    12'h090: begin
                        tx_sample_valid <= 1;
                        tx_sample_data <= source_data_stage[23:0];
                        tx_sample_channel <= source_meta_stage[15:0];
                        tx_sample_last <= source_meta_stage[16];
                        tx_sample_time <= source_time_stage;
                    end
                    12'h0b0: capture_full <= 0;
                    12'h0bc: output_full <= 0;
                    12'h0c0: begin
                        snapshot_seq <= snapshot_seq + 1;
                        snapshot_now <= now_ns;
                        snapshot_counts[0] <= received_count;
                        snapshot_counts[1] <= duplicate_count;
                        snapshot_counts[2] <= late_count;
                        snapshot_counts[3] <= lost_count;
                        snapshot_counts[4] <= invalid_count;
                        snapshot_counts[5] <= unknown_flow_count;
                        snapshot_counts[6] <= wrong_generation_count;
                        snapshot_counts[7] <= path_mismatch_count;
                        snapshot_counts[8] <= tx_error_count;
                        snapshot_counts[9] <= write_error_count;
                        snapshot_counts[10] <= cfg_error_count;
                        snapshot_counts[11] <= cfg_complete_count;
                    end
                    default: begin end
                endcase
            end
        end
    end

    tunnel_media_engine #(
        .CHANNELS(CHANNELS), .PACKET_SAMPLES(PACKET_SAMPLES),
        .LATENCY_SAMPLES(LATENCY_SAMPLES), .RATE_HZ(RATE_HZ), .RING_SLOTS(RING_SLOTS)
    ) engine (
        .clk(clk), .rst(!aresetn || core_reset), .clock_step(1'b0),
        .time_valid(time_valid), .now_ns({16'd0, now_ns}),
        .cfg_valid(cfg_valid), .cfg_ready(cfg_ready), .cfg_error(cfg_error),
        .cfg_flow_id(cfg_flow_id), .cfg_generation(cfg_generation), .cfg_activate(cfg_activate),
        .rx_valid(rx_valid), .rx_ready(rx_ready), .rx_data(rx_data), .rx_last(rx_last),
        .rx_path(rx_path), .rx_frame_ok(rx_frame_ok), .rx_empty(1'b0), .rx_arrival_ns({16'd0, rx_arrival_ns}),
        .present_valid(present_valid), .present_ready(present_ready), .present_time(present_time),
        .sample_valid(sample_valid), .sample_ready(sample_ready), .sample_data(sample_data),
        .sample_channel(sample_channel), .sample_time(sample_time),
        .sample_last(sample_last), .sample_missing(sample_missing),
        .tx_sample_valid(tx_sample_valid), .tx_sample_ready(tx_sample_ready),
        .tx_sample_data(tx_sample_data), .tx_sample_channel(tx_sample_channel),
        .tx_sample_time(tx_sample_time), .tx_sample_last(tx_sample_last),
        .tx_valid(tx_valid), .tx_ready(tx_ready), .tx_data(tx_data), .tx_last(tx_last),
        .received_count(received_count), .duplicate_count(duplicate_count),
        .late_count(late_count), .lost_count(lost_count), .invalid_count(invalid_count),
        .unknown_flow_count(unknown_flow_count), .wrong_generation_count(wrong_generation_count),
        .path_mismatch_count(path_mismatch_count), .tx_error_count(tx_error_count)
    );
    // AWPROT/ARPROT are accepted; protection policy belongs to the PS interconnect.
endmodule

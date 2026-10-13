// PS owns the ClockMachine and servo. This block only applies explicit actions.
// All ports are synchronous to clk. No board address map or CDC is implied.
module tunnel_disciplined_clock #(
    parameter integer REF_HZ = 125000000,
    parameter integer EVENT_DEPTH = 4
) (
    input wire clk, rst,
    input wire cmd_valid,
    output wire cmd_ready,
    input wire [2:0] cmd_op, // 0 seed, 1 signed step, 2 frequency, 3 state/epoch
    input wire [63:0] cmd_seconds,
    input wire [31:0] cmd_nanoseconds,
    input wire signed [127:0] cmd_delta_ns,
    input wire signed [63:0] cmd_frequency_ppt,
    input wire [31:0] cmd_epoch,
    input wire cmd_rate_96k, cmd_time_valid,
    input wire [2:0] cmd_state, // Rust ClockState 0..5; 6 off
    output reg cmd_rsp_valid,
    input wire cmd_rsp_ready,
    output reg [3:0] cmd_rsp_error,

    output wire [47:0] seconds,
    output wire [31:0] nanoseconds, fraction,
    output reg [79:0] now_ns,
    output reg [63:0] media_time,
    output reg sample_edge, clock_step, timestamp_flush,
    output wire time_valid, media_valid,
    output reg initialized, time_overflow, media_overflow,
    output reg rate_96k,
    output reg [2:0] clock_state,
    output reg [31:0] epoch,
    output reg [63:0] timeline,
    output reg signed [63:0] frequency_ppt,
    output reg [63:0] increment_q32,

    input wire snapshot_req_valid,
    output wire snapshot_req_ready,
    output reg snapshot_valid,
    input wire snapshot_ready,
    output reg [47:0] snapshot_seconds,
    output reg [31:0] snapshot_nanoseconds, snapshot_fraction,
    output reg [63:0] snapshot_media, snapshot_timeline,
    output reg [31:0] snapshot_epoch,
    output reg [2:0] snapshot_state,
    output reg snapshot_time_valid, snapshot_media_valid,
    output reg signed [63:0] snapshot_frequency_ppt,

    input wire rx_event_valid, rx_event_dropped,
    output wire rx_event_ready,
    input wire [79:0] rx_event_identity,
    input wire rx_event_path,
    input wire [3:0] rx_event_type,
    input wire [15:0] rx_event_sequence,
    input wire [63:0] rx_event_cookie,
    output wire rx_timestamp_valid,
    input wire rx_timestamp_ready,
    output wire [373:0] rx_timestamp_data,
    output wire [31:0] rx_queue_level, rx_overflow_count, rx_flushed_count,
    output wire rx_overflow,

    input wire tx_event_valid, tx_event_dropped,
    output wire tx_event_ready,
    input wire [79:0] tx_event_identity,
    input wire tx_event_path,
    input wire [3:0] tx_event_type,
    input wire [15:0] tx_event_sequence,
    input wire [63:0] tx_event_cookie,
    output wire tx_timestamp_valid,
    input wire tx_timestamp_ready,
    output wire [373:0] tx_timestamp_data,
    output wire [31:0] tx_queue_level, tx_overflow_count, tx_flushed_count,
    output wire tx_overflow
);
    localparam [127:0] PPT = 128'd1000000000000;
    localparam [127:0] INC_NUMERATOR = 128'd1000000000 << 32;
    localparam [127:0] INC_DENOMINATOR = 128'(REF_HZ) * PPT;
    localparam [63:0] NOMINAL_INCREMENT = 64'((INC_NUMERATOR * PPT + INC_DENOMINATOR/2) / INC_DENOMINATOR);
    localparam [63:0] SECOND_Q32 = 64'd1000000000 << 32;
    localparam [2:0] MASTER = 3'd5, CLAIMING = 3'd4, OFF = 3'd6;

    reg [47:0] seconds_reg;
    reg [47:0] seconds_plus_one, now_high_plus_one;
    reg [63:0] nanoseconds_q32;
    reg valid_reg;
    reg [47:0] sample_distance_q32;
    reg [1:0] next_sample_remainder;
    assign seconds = seconds_reg;
    assign nanoseconds = nanoseconds_q32[63:32];
    assign fraction = nanoseconds_q32[31:0];
    assign time_valid = valid_reg && initialized && !time_overflow;
    assign media_valid = time_valid && !media_overflow;
    wire frequency_result_valid, frequency_busy;
    wire [63:0] frequency_increment;
    wire initialize_valid, initialize_busy;
    wire [3:0] initialize_error;
    wire [47:0] load_seconds;
    wire [31:0] load_nanoseconds, load_fraction;
    wire [79:0] load_now_ns;
    wire [47:0] load_distance_q32;
    wire [63:0] load_media;
    wire load_media_overflow;
    wire [1:0] load_remainder;
    wire response_available = !rst && (!cmd_rsp_valid || cmd_rsp_ready);
    assign cmd_ready = response_available &&
        (cmd_op == 0 ? (seed_error != 0 || initialize_valid) :
         cmd_op == 1 ? (step_error != 0 || initialize_valid) :
         cmd_op == 2 ? (frequency_error != 0 || frequency_result_valid) : 1'b1);
    assign snapshot_req_ready = !rst && (!snapshot_valid || snapshot_ready);

    // Only the fraction carry is used: it feeds the now_ns low word.
    /* verilator lint_off UNUSEDSIGNAL */
    wire [32:0] fraction_sum = {1'b0, fraction} + {1'b0, increment_q32[31:0]};
    /* verilator lint_on UNUSEDSIGNAL */
    // ns + increment >= 1 s exactly when ns >= 1 s - increment. The threshold
    // register changes only with the increment, so the sum, the wrapped sum
    // and the carry are three parallel carry chains, not two in series
    // (125 MHz timing). Both operands are below 2^63, so nothing wraps.
    reg [63:0] second_threshold_q32;
    wire [63:0] next_ns_q32 = nanoseconds_q32 + increment_q32;
    wire [63:0] wrapped_ns_q32 = nanoseconds_q32 - second_threshold_q32;
    wire second_carry = nanoseconds_q32 >= second_threshold_q32;
    wire [47:0] next_seconds = second_carry ? seconds_plus_one : seconds_reg;
    wire [63:0] normalized_ns_q32 = second_carry ? wrapped_ns_q32 : next_ns_q32;
    wire tick_overflow = second_carry && seconds_reg == 48'hffffffffffff;
    wire [32:0] next_now_low = {1'b0, now_ns[31:0]} + {1'b0, increment_q32[63:32]} + 33'(fraction_sum[32]);
    wire [79:0] next_now_ns = {next_now_low[32] ? now_high_plus_one : now_ns[79:32], next_now_low[31:0]};

    // All conversion work is serial preparation. No divider or servo is in
    // the per-cycle time and sample datapath.
    reg [3:0] command_error;
    reg [3:0] seed_error, step_error, frequency_error, state_error;
    // 125 MHz decode: timeline == 2^64-1 is kept as a register that changes
    // only with the timeline, and +/-500,000,000 ppt fits in 30-bit signed,
    // so the range check needs no 64-bit comparator.
    reg timeline_exhausted;
    wire signed [29:0] frequency_low = cmd_frequency_ppt[29:0];
    wire frequency_in_range = (&cmd_frequency_ppt[63:29] || !(|cmd_frequency_ppt[63:29])) &&
        frequency_low >= -30'sd500000000 && frequency_low <= 30'sd500000000;
    wire accept = cmd_valid && cmd_ready;
    // Isolate unrelated command validation from the high-fanout timeline
    // gates. In particular frequency range checks cannot gate FIFO captures.
    wire apply_seed = cmd_valid && response_available && cmd_op == 0 && initialize_valid && seed_error == 0;
    wire apply_step = cmd_valid && response_available && cmd_op == 1 && initialize_valid && step_error == 0;
    wire apply_state = cmd_valid && response_available && cmd_op == 3 && state_error == 0;
    wire apply_frequency = cmd_valid && response_available && cmd_op == 2 && frequency_result_valid && frequency_error == 0;
    wire load_time = apply_seed || apply_step;
    wire change_epoch = apply_state &&
        (cmd_epoch != epoch || (cmd_state == OFF && clock_state != OFF));
    wire flush_events = load_time || change_epoch;
    wire load_rate = cmd_op == 0 ? cmd_rate_96k : rate_96k;
    wire state_invalid = cmd_state > OFF || (cmd_state == OFF && cmd_time_valid) ||
        ((cmd_state == MASTER || cmd_state == CLAIMING || cmd_state == 3'd3 || cmd_state == 3'd2) && !cmd_time_valid);
    always @* begin
        seed_error = 0;
        if (clock_state == MASTER || clock_state == CLAIMING) seed_error = 4'd2;
        else if (cmd_seconds[63:48] != 0 || cmd_nanoseconds >= 32'd1000000000) seed_error = 4'd3;
        else if (state_invalid) seed_error = 4'd7;
        else if (timeline_exhausted) seed_error = 4'd8;
        step_error = 0;
        if (clock_state == MASTER || clock_state == CLAIMING) step_error = 4'd2;
        else if ((!initialized || time_overflow) && !initialize_busy) step_error = 4'd4;
        else if (initialize_valid) step_error = initialize_error != 0 ? initialize_error : (time_overflow ? 4'd4 : 4'd0);
        if (step_error == 0 && timeline_exhausted) step_error = 4'd8;
        frequency_error = 0;
        if (!frequency_in_range) frequency_error = 4'd5;
        state_error = 0;
        if (cmd_rate_96k != rate_96k) state_error = 4'd6;
        else if (cmd_time_valid && (!initialized || time_overflow)) state_error = 4'd4;
        else if (state_invalid) state_error = 4'd7;
        else if ((cmd_epoch != epoch || (cmd_state == OFF && clock_state != OFF)) &&
                 timeline_exhausted) state_error = 4'd8;
        case (cmd_op)
            3'd0: command_error = seed_error;
            3'd1: command_error = step_error;
            3'd2: command_error = frequency_error;
            3'd3: command_error = state_error;
            default: command_error = 4'd1;
        endcase
    end

    wire [2:0] advanced_remainder = {1'b0, next_sample_remainder} + (rate_96k ? 3'd2 : 3'd1);
    wire sample_carry = advanced_remainder >= 3;
    wire [48:0] sample_difference = {1'b0, sample_distance_q32} - {1'b0, increment_q32[47:0]};
    wire sample_due = sample_difference[48] || sample_difference == 0;
    wire [15:0] sample_period_ns = (rate_96k ? 16'd10416 : 16'd20833) + 16'(sample_carry);
    initial begin
        if (REF_HZ < 1000000 || REF_HZ > 1000000000) $fatal(1, "REF_HZ must be 1 MHz through 1 GHz");
    end
    always @(posedge clk) begin
        if (rst) begin
            seconds_reg <= 0;
            seconds_plus_one <= 1;
            now_high_plus_one <= 1;
            nanoseconds_q32 <= 0;
            now_ns <= 0;
            valid_reg <= 0;
            initialized <= 0;
            time_overflow <= 0;
            media_overflow <= 0;
            rate_96k <= 0;
            clock_state <= OFF;
            epoch <= 0;
            timeline <= 0;
            timeline_exhausted <= 0;
            frequency_ppt <= 0;
            increment_q32 <= NOMINAL_INCREMENT;
            second_threshold_q32 <= SECOND_Q32 - NOMINAL_INCREMENT;
            media_time <= 0;
            sample_distance_q32 <= 0;
            next_sample_remainder <= 0;
            sample_edge <= 0;
            clock_step <= 0;
            timestamp_flush <= 0;
            cmd_rsp_valid <= 0;
            cmd_rsp_error <= 0;
        end else begin
            // These carries cannot happen on consecutive cycles (minimum
            // reference 1 MHz). Prepare wide upper-word increments in parallel.
            seconds_plus_one <= seconds_reg + 1'b1;
            now_high_plus_one <= now_ns[79:32] + 1'b1;
            sample_edge <= 0;
            clock_step <= load_time;
            timestamp_flush <= flush_events;
            if (cmd_rsp_valid && cmd_rsp_ready) cmd_rsp_valid <= 0;
            // Local timestamps run before system time is valid. PS initializes
            // a local epoch for acquisition; media remains validity-gated.
            if (!time_overflow) begin
                if (tick_overflow) begin
                    time_overflow <= 1;
                    valid_reg <= 0;
                end else begin
                    seconds_reg <= next_seconds;
                    nanoseconds_q32 <= normalized_ns_q32;
                    now_ns <= next_now_ns;
                    // Keep the media phase while invalid; re-validating does
                    // not create a backlog of old edges.
                    if (initialized && !media_overflow) begin
                        if (sample_due) begin
                            if (media_time == 64'hffffffffffffffff) media_overflow <= 1;
                            else begin
                                media_time <= media_time + 1'b1;
                                sample_edge <= media_valid;
                                sample_distance_q32 <= sample_difference[47:0] + {sample_period_ns, 32'b0};
                                next_sample_remainder <= 2'(sample_carry ? advanced_remainder - 3'd3 : advanced_remainder);
                            end
                        end else begin
                            sample_distance_q32 <= sample_difference[47:0];
                        end
                    end
                end
            end
            if (accept) begin
                cmd_rsp_valid <= 1;
                cmd_rsp_error <= command_error;
            end
            if (apply_frequency) begin
                frequency_ppt <= cmd_frequency_ppt;
                increment_q32 <= frequency_increment;
                second_threshold_q32 <= SECOND_Q32 - frequency_increment;
            end
            if (apply_seed || apply_state) begin
                clock_state <= cmd_state;
                valid_reg <= cmd_time_valid;
                epoch <= cmd_epoch;
                if (!cmd_time_valid) sample_edge <= 0;
            end
            if (load_time) begin
                seconds_reg <= load_seconds;
                seconds_plus_one <= load_seconds + 1'b1;
                now_high_plus_one <= load_now_ns[79:32] + 1'b1;
                nanoseconds_q32 <= {load_nanoseconds, load_fraction};
                now_ns <= load_now_ns;
                initialized <= 1;
                time_overflow <= 0;
                media_overflow <= load_media_overflow;
                media_time <= load_media;
                sample_distance_q32 <= load_distance_q32;
                next_sample_remainder <= load_remainder;
                sample_edge <= 0;
                if (apply_seed) rate_96k <= cmd_rate_96k;
            end
            if (flush_events) begin
                timeline <= timeline + 1'b1;
                timeline_exhausted <= timeline == 64'hfffffffffffffffe;
            end
        end
    end

    tunnel_clock_initialize initialize_control (
        .clk(clk), .rst(rst),
        .start(cmd_valid && response_available && !initialize_busy && !initialize_valid &&
               ((cmd_op == 0 && seed_error == 0) || (cmd_op == 1 && step_error == 0))),
        .consume(accept && cmd_op < 2 && initialize_valid), .is_step(cmd_op == 1),
        .req_seconds(cmd_seconds), .req_nanoseconds(cmd_nanoseconds), .req_delta_ns(cmd_delta_ns),
        .now_ns(now_ns), .fraction(fraction), .increment_q32(increment_q32), .rate_96k(load_rate),
        .busy(initialize_busy), .valid(initialize_valid), .error(initialize_error),
        .result_seconds(load_seconds), .result_nanoseconds(load_nanoseconds), .result_fraction(load_fraction),
        .result_ns(load_now_ns), .result_media(load_media), .result_media_overflow(load_media_overflow),
        .result_distance_q32(load_distance_q32), .result_remainder(load_remainder)
    );

    tunnel_clock_frequency #(.REF_HZ(REF_HZ)) frequency_control (
        .clk(clk), .rst(rst),
        .start(cmd_valid && response_available && cmd_op == 2 && frequency_error == 0 && !frequency_busy && !frequency_result_valid),
        .consume(accept && cmd_op == 2 && command_error == 0),
        .frequency_ppt(cmd_frequency_ppt), .busy(frequency_busy),
        .valid(frequency_result_valid), .increment_q32(frequency_increment)
    );

    always @(posedge clk) begin
        if (rst) begin
            snapshot_valid <= 0;
            snapshot_seconds <= 0;
            snapshot_nanoseconds <= 0;
            snapshot_fraction <= 0;
            snapshot_media <= 0;
            snapshot_timeline <= 0;
            snapshot_epoch <= 0;
            snapshot_state <= OFF;
            snapshot_time_valid <= 0;
            snapshot_media_valid <= 0;
            snapshot_frequency_ppt <= 0;
        end else begin
            if (snapshot_valid && snapshot_ready) snapshot_valid <= 0;
            if (snapshot_req_valid && snapshot_req_ready) begin
                snapshot_valid <= 1;
                snapshot_seconds <= seconds;
                snapshot_nanoseconds <= nanoseconds;
                snapshot_fraction <= fraction;
                snapshot_media <= media_time;
                snapshot_timeline <= timeline;
                snapshot_epoch <= epoch;
                snapshot_state <= clock_state;
                snapshot_time_valid <= time_valid;
                snapshot_media_valid <= media_valid;
                snapshot_frequency_ppt <= frequency_ppt;
            end
        end
    end

    wire capture_enabled = initialized && !time_overflow;
    wire [373:0] rx_record = {timeline, epoch, rx_event_identity, rx_event_path,
        rx_event_type, rx_event_sequence, rx_event_cookie, time_valid, seconds, nanoseconds, fraction};
    wire [373:0] tx_record = {timeline, epoch, tx_event_identity, tx_event_path,
        tx_event_type, tx_event_sequence, tx_event_cookie, time_valid, seconds, nanoseconds, fraction};
    tunnel_timestamp_queue #(.DEPTH(EVENT_DEPTH)) rx_queue (
        .clk(clk), .rst(rst), .flush(flush_events), .enabled(capture_enabled),
        .in_valid(rx_event_valid), .dropped(rx_event_dropped), .in_ready(rx_event_ready), .in_data(rx_record),
        .out_valid(rx_timestamp_valid), .out_ready(rx_timestamp_ready), .out_data(rx_timestamp_data),
        .level(rx_queue_level), .overflow_count(rx_overflow_count), .flushed_count(rx_flushed_count), .overflow(rx_overflow)
    );
    tunnel_timestamp_queue #(.DEPTH(EVENT_DEPTH)) tx_queue (
        .clk(clk), .rst(rst), .flush(flush_events), .enabled(capture_enabled),
        .in_valid(tx_event_valid), .dropped(tx_event_dropped), .in_ready(tx_event_ready), .in_data(tx_record),
        .out_valid(tx_timestamp_valid), .out_ready(tx_timestamp_ready), .out_data(tx_timestamp_data),
        .level(tx_queue_level), .overflow_count(tx_overflow_count), .flushed_count(tx_flushed_count), .overflow(tx_overflow)
    );
endmodule

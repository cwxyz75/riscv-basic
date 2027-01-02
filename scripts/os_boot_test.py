#!/usr/bin/env python3
"""Headless boot test for the OS track (milestone S0).

Usage: os_boot_test.py OS_KERNEL_ELF [FAILING_OS_KERNEL_ELF [ROUND_ROBIN_OS_KERNEL_ELF]]

Boots the kernel in QEMU with no display and reads the structured lines it prints
on the serial port (OS-ARCHITECTURE.md, "Structured test output"):

    ##BOOT <name> <version>
    ##TEST <name> PASS
    ##TEST <name> FAIL <detail>
    ##PANIC <message>
    ##DONE pass=<n> fail=<n>

The machine type comes from $OS_MACHINE (default `virt,aia=aplic-imsic,iommu-sys=on`, the AIA and the platform IOMMU, which the kernel requires: plain
`virt` has only a PLIC and the kernel refuses to boot on it, PL6); the CPU is always `-cpu rva23s64` (the kernel refuses to boot below the profile, OD47, OD127); only `make os-boot-test-cpu-neg` sets $OS_CPU, to boot a CPU without the profile and expect the refusal. The kernel must report every test in REQUIRED, and it is booted with `-m 272M` (the
size the harness gives it: `OS_RAM`, default 272M, and `ram=` on the kernel line says which). The verdict comes from the kernel's exit status (QEMU's test finisher device:
0 for pass, nonzero for fail) AND the lines, which must agree with each other. If
a second kernel is given (built with its `fail-demo` feature, which makes one test
fail on purpose), this checks that failure is detected: nonzero exit status, a
FAIL line, and `fail=1` in the summary. A harness that cannot see a failure proves
nothing.

This parser is deliberately written separately from the Rust code that prints the
lines (`kcore::testlog`), so the two cannot share a misreading of the format.
"""
import contextlib
import io
import bisect
import os
import re
import shutil
import struct
import subprocess
import tempfile
import threading
import time
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import refused_devices  # noqa: E402  (IOMMU-SPEC amendment 2026-11-27 part 2, L7: the devices no test machine carries)
import host_fixtures  # noqa: E402  (T195: the servers the guest connects to, on ports of their own per boot)
import host_stall  # noqa: E402  (T284: OS_HOST_STALL stops the emulator on purpose, to show what a host pause does)
import host_cores  # noqa: E402  (OD183: no more harts in flight than the host has cores; a boot that would exceed them is refused)
import qemu_monitor  # noqa: E402  (QEMU's listeners on unix sockets, and host forwards slirp binds itself: no loopback-port race)
from host_fixtures import file21, tcp_pattern  # noqa: E402

# The suite boots' memory. 272M and not 256M while the user programs are statically linked beside the dynamic ones (OD538): the boot image is resident twice
# (the kernel's own bytes and the suite's VMO of them), and at 256M the tests that take the whole machine had no room left. DL8 takes it back (work/DL8.md).
DEFAULT_RAM = "272M"
# The machine the OS track runs on (OD75): AIA (APLIC + IMSIC), required since PL6 (inter-hart interrupts are IMSIC messages).
DEFAULT_MACHINE = "virt,aia=aplic-imsic,iommu-sys=on"
# A boot is judged on progress, not on total time (T157, OD140): it fails when the guest prints nothing for STALL seconds (a hang),
# or when it runs past TIMEOUT (a ceiling far above any healthy run, a runaway). A loaded host (a CI runner, ten busy cores) slows
# a healthy suite several times over; a fixed total budget then reads that slowness as a failure.
TIMEOUT = int(os.environ.get("OS_BOOT_TIMEOUT", "1800"))
STALL = int(os.environ.get("OS_BOOT_STALL", "180"))
PEEK = int(os.environ.get("OS_BOOT_PEEK", "45"))  # seconds of silence after which the harts are looked at once, with no kill (`wait_streaming`)
TIMEOUT_REASON = [f"timed out after {TIMEOUT} s"]

# Tests the kernel must report, by name. A kernel that silently drops a test must
# not pass (S1). Keep in step with `kernel/src/selftest.rs` and `main.rs`.
REQUIRED = [
    "bss_is_zeroed", "iommu_translation_matches_the_tables", "latch_works_on_the_target", "harts_come_online", "ipi_reaches_every_hart", "a_wake_preempts_a_lower_priority_hart", "user_threads_run_in_parallel", "a_hart_that_holds_the_others_stopped_keeps_its_thread", "a_payer_of_a_dying_list_keeps_the_collector_busy", "teardown_with_threads_on_other_harts", "unmap_while_siblings_touch", "a_shootdown_reaches_the_harts_the_space_ran_on", "a_trimmed_kernel_stack_is_gone_from_every_hart", "kill_a_spinner_on_another_hart", "smp_churn_stress", "lock_order_violations_are_detected", "idle_harts_take_no_timer_ticks",
    "paging_enabled", "runs_in_the_upper_half", "low_half_is_empty",
    "kernel_mappings_are_w_xor_x", "kernel_sections_have_the_right_permissions",
    "direct_map_does_not_alias_the_image", "ram_matches_the_machine", "the_console_is_where_the_boot_line_says", "the_image_is_where_the_loader_put_it", "kaslr_choice_follows_the_seed", "the_entropy_pool_is_seeded_as_the_tree_says", "heap_works", "frame_database_is_sane", "kernel_windows_hold_what_their_formulas_say",
    "lazy_commit_on_read", "kernel_fault_keeps_its_path", "lazy_commit_on_write", "unmapped_region_is_gone",
    "fault_outside_region_is_refused", "write_to_read_only_region_is_refused",
    "shared_vmo_is_one_memory", "churn_does_not_leak", "a_stale_uid_opens_the_void_in_the_kernels_session", "a_family_with_a_fence_sleeper_linked_stays_until_the_walks_end_wakes_it",
    # S2: threads, timer, scheduler
    "the_boot_thread_is_not_charged_for_boot", "timer_ticks_advance", "a_large_allocation_is_a_frame_run_that_comes_back_exactly", "a_large_table_asks_for_no_run_above_the_stated_order", "the_early_boot_arena_kept_its_margin", "frame_cache_serves_and_accounts", "slab_serves_small_objects_and_everything_comes_back", "a_frame_is_taken_under_the_memory_locks_and_the_heap", "slabs_refill_inline_without_a_pool", "wfi_returns_with_interrupts_masked", "rt_threads_take_the_harts", "a_pager_need_is_taken_only_by_its_thread", "long_idle_suspends_and_a_short_sleeper_does_not", "pack_keeps_light_threads_on_few_harts", "harts_go_offline_and_come_back", "a_hart_going_offline_waits_for_its_bag", "a_switch_asked_for_during_a_drain_is_made_before_it_returns", "user_mode_ticks_take_no_timer_ticks", "user_clock_get_and_yield_take_no_timer_ticks", "threads_start_run_and_finish", "many_threads_do_not_leak",
    "sleep_wakes_on_time", "idle_runs_when_nothing_else_does",
    "a_late_timer_interrupt_names_what_held_it", "wake_before_block_is_not_lost", "producer_consumer_loses_no_wakeup",
    "equal_priority_hogs_share_the_cpu", "two_waiters_on_one_queue_wake_in_order",
    "a_thread_can_spawn_threads", "joining_nothing_does_not_hang",
    "stack_guard_damage_is_detected", "a_freed_stack_that_is_written_is_caught", "the_stack_budget_check_trips_on_deep_recursion", "fp_unit_is_off", "scheduler_class_is_fixed_priority",
    "higher_priority_runs_at_once_on_spawn", "wake_many_makes_every_waiter_runnable_before_any_runs", "lower_priority_waits_for_higher",
    "set_priority_takes_effect", "realtime_thread_stays_responsive_under_load",
    "the_latency_test_can_fail",
    # S3b: user mode (the first group is reported by the user-level suite `init`, the second
    # by the kernel about processes)
    "user_mode_runs_and_prints", "clock_advances_in_user_mode", "unknown_syscalls_are_refused",
    "debug_write_pointer_rules", "the_kernel_started_process_gets_its_roots_in_its_startup_message", "a_launched_program_holds_no_root", "debug_calls_need_a_debug_resource", "handle_syscalls_reject_bad_values", "a_process_holds_twenty_thousand_handles", "event_syscalls",
    "channel_round_trip", "channel_sends_handles", "channel_syscall_errors",
    "big_messages_are_copied_outside_the_object_lock",
    "hart_calls_need_the_resource_and_take_harts_offline_and_back",
    "system_suspend_is_gated_and_not_supported_without_the_firmware",
    "system_set_placement_needs_the_resource_and_changes_the_policy",
    "channel_buffer_too_small_keeps_message", "a_peek_with_dup_of_a_call_request_that_carries_a_handle_is_bad_state", "buffers_are_validated_before_a_read",
    "a_plain_message_with_a_txid_wakes_no_call", "channel_peer_closed", "user_cannot_forge_kernel_lines",
    "rights_cannot_be_widened", "stack_grows_lazily", "syscall_layer_bounds",
    "cycles_do_not_grow_memory",
    "a_cycle_of_channels_is_freed_by_the_collector_and_no_call_pays_for_a_pass",
    "a_creation_short_of_room_takes_no_second_section", "a_call_that_reaps_at_its_send_takes_no_second_section", "a_call_that_reaps_as_it_takes_its_reply_takes_no_second_section", "a_thread_joined_at_its_jobs_limit_can_be_made_again", "threads_that_end_together_are_uncharged_one_a_hart_at_most", "a_cpu_timer_set_on_an_ending_thread_fires", "a_threads_cpu_time_never_steps_back_as_it_ends",
    "user_programs_are_embedded", "init_runs_in_user_mode_and_passes",
    "process_teardown_returns_every_frame", "kernel_windows_hold_what_their_formulas_say_after_init", "kernel_stack_budget", "process_exit_releases_all_objects",
    "user_store_to_kernel_memory_is_fatal", "user_load_from_kernel_memory_is_fatal",
    "user_store_to_own_text_is_fatal", "user_jump_to_data_is_fatal",
    "user_privileged_instruction_is_fatal", "user_jump_to_unmapped_memory_is_fatal",
    "user_null_pointer_load_is_fatal", "user_exit_code_is_reported",
    "a_corrupt_program_is_refused_without_leaks", "a_program_built_for_another_abi_is_not_started",
    "registers_survive_a_syscall", "wide_arguments_are_not_truncated",
    "channel_read_checks_the_message_not_the_capacity", "user_jump_to_kernel_text_is_fatal",
    "a_syscall_with_sp_in_the_kernel_is_harmless", "the_stack_has_a_guard_page",
    "kernel_top_level_slots_are_stable", "two_processes_do_not_share_memory",
    "yielding_processes_do_not_share_memory",
    "two_process_teardown_returns_every_frame",
    "the_frame_ledger_is_exact_while_the_boot_loader_builds_a_program",
    "wait_arguments_are_checked", "wait_returns_at_once_when_the_condition_holds",
    "wait_with_deadline_zero_polls", "wait_times_out_at_the_deadline",
    "wait_is_woken_by_a_message", "channel_call_round_trip",
    "channel_call_skips_unrelated_messages",
    "channel_call_times_out_but_the_request_was_sent", "channel_call_buffer_too_small",
    "channel_call_argument_errors", "wait_and_call_argument_edges", "channel_call_carries_handles",
    "kernel_ends_survive_a_sweep", "wait_is_woken_by_the_peer_closing",
    "vmo_basics", "process_map_argument_checks", "process_start_argument_checks", "fetch_the_program_image", "child_exit_code_and_terminated_signal", "programs_are_placed_at_random", "the_system_library_is_in_every_process", "the_library_clock_makes_no_kernel_entry", "child_faults_are_contained", "parent_and_child_talk", "kill_a_spinning_child", "a_decommit_under_a_dying_mapper_keeps_the_books", "a_sole_holders_cow_write_costs_one_shootdown", "kill_a_blocked_child", "closing_the_last_process_handle_kills_the_child", "a_process_that_never_started_can_be_killed", "processes_that_never_started_end_without_a_sweep_each", "process_self_and_mapping_into_ourselves", "many_children_do_not_leak", "killing_a_job_of_200_processes_tears_them_all_down", "vmo_closed_while_mapped_keeps_its_pages", "caller_stack_argument_checks", "threads_share_memory_and_report_exit_codes", "a_user_signal_wakes_a_blocked_thread", "thread_limit_and_slots_are_reused", "second_thread_outlives_the_first", "a_thread_can_end_the_whole_process", "a_fault_in_any_thread_ends_the_process", "the_last_thread_sets_the_exit_code", "many_threaded_children_do_not_leak", "threads_created_but_not_run_when_the_process_ends", "kill_a_process_that_is_creating_threads", "a_thread_handle_closed_early_is_harmless", "a_thread_hog_cannot_exhaust_the_kernel", "wake_baseline_bystanders_and_counters", "sending_a_waited_handle_ends_a_siblings_wait", "port_waiters_are_not_woken_by_unrelated_syscalls", "futex_sleepers_are_not_woken_by_unrelated_syscalls", "fp_state_is_private_to_each_thread_and_process", "vector_state_is_private_to_each_thread_and_process", "socket_syscalls", "socket_end_of_stream", "socket_half_close", "no_dma_device_outside_the_iommu", "device_caps_need_the_resource", "port_oneshot_rearm_and_many_bindings", "benchmarks_run_and_report", "blk_round_trip", "blk_driver_restart", "blk_reports_read_only_io_errors_and_timeouts", "c_transcript_matches_the_host", "lua_script_matches_the_host_build", "lua_upstream_calls", "lua_upstream_closure", "lua_upstream_constructs", "lua_upstream_events", "lua_upstream_goto", "lua_upstream_literals", "lua_upstream_locals", "lua_upstream_math", "lua_upstream_nextvar", "lua_upstream_pm", "lua_upstream_sort", "lua_upstream_strings", "lua_upstream_utf8", "lua_upstream_vararg", "lua_upstream_bitwise", "lua_upstream_tpack", "lua_upstream_coroutine", "lua_upstream_errors", "lua_upstream_db", "lua_upstream_gc", "lua_upstream_gengc", "lua_upstream_cstack", "lua_upstream_attrib", "lua_upstream_files", "futex_argument_errors", "several_waiters_on_one_port_are_woken_in_turn", "a_binding_ends_with_the_handle_it_was_made_through", "a_call_lends_its_priority_to_the_server", "a_net_request_lends_its_priority_to_the_stack", "pi_futex_bounds_inversion", "pi_futex_owner_death_poisons", "pi_futex_deadlock_is_refused", "pi_futex_argument_errors", "futex_times_out_not_early", "futex_wake_counts_and_fifo", "kill_a_futex_waiter", "mutex_excludes_across_harts", "condvar_producer_consumer", "once_and_semaphore", "backstops_follow_the_ram_of_the_machine", "reserved_abi_space_is_refused", "basic_golden_corpus_on_the_target", "devmgr_starts_blkd_for_the_disk", "fsd_keeps_files_across_a_restart", "fsd_a_full_volume_is_no_space_and_the_space_comes_back", "launcher_gives_each_program_its_own_account_on_fsd", "clock_service_reports_the_rtc", "a_restart_refused_for_memory_leaves_the_supervisor_running", "a_login_refused_for_memory_leaves_sessiond_running", "a_sessions_services_share_their_text", "net_a_restart_refused_for_memory_leaves_netsup_running", "volmgr_serves_volumes_by_the_table", "volmgr_retries_a_busy_device_and_publishes_only_mounted_volumes", "devd_serves_null_and_zero", "symlinks_are_followed_by_the_client_not_the_server", "a_child_has_no_device_authority", "interrupt_object_fires_and_masks", "device_interrupts_arrive_where_asked", "interrupt_identities_above_63_work", "interrupt_moves_do_not_lose_or_leak", "iommu_is_on_and_denies_by_default", "iommu_denies_messages_by_default", "iodomain_maps_exactly_what_was_granted", "iodomain_map_takes_windows_in_slices", "iodomain_unmap_stops_the_device", "iodomain_faults_reach_the_supervisor", "iodomain_outlives_its_makers", "iodomain_calls_check_handles_rights_and_arguments", "msi_granted_vector_is_delivered", "iodomain_grants_vectors_to_2047", "iodomain_destroy_takes_windows_in_slices", "iodomain_window_is_a_tebibyte_and_its_chunks_follow_use", "interrupt_path_takes_no_global_lock", "device_calls_take_no_global_lock", "iommu_unit_lock_per_submission", "vector_placement_retries", "msi_ungranted_vector_faults", "msi_forgery_faults", "msi_revoke_stops_the_vector", "msi_destroy_revokes_every_vector", "vector_calls_check_handles_rights_and_arguments", "hostile_dma_at_a_kernel_address", "hostile_dma_at_another_process_frame", "hostile_dma_at_another_device_buffer", "hostile_dma_at_another_device_bar", "hostile_dma_at_an_interrupt_file", "hostile_dma_one_page_past_its_buffer", "hostile_dma_through_a_read_only_mapping", "hostile_dma_after_its_own_unmap", "hostile_dma_after_the_domain_is_destroyed", "hostile_dma_after_its_supervisor_died", "hostile_msi_at_another_device_vector", "hostile_msi_at_the_inter_hart_identity", "hostile_msi_at_the_iommu_identity", "hostile_msi_on_an_ungranted_vector", "hostile_msi_with_a_wrong_data_word", "hostile_msi_after_the_vector_is_revoked", "hostile_cannot_map_without_the_dma_right", "hostile_cannot_map_writable_without_write", "hostile_cannot_destroy_its_domain", "hostile_cannot_grant_itself_a_vector", "hostile_cannot_read_or_wait_for_its_faults", "hostile_learns_no_physical_address", "hostile_maps_until_its_job_refuses", "hostile_child_job_is_held_to_the_parents_limits", "every_driver_job_has_finite_io_limits", "dma_survives_a_dead_supervisor", "socket_ends_travel_over_channels", "a_child_reads_a_socket_to_the_end", "a_blocked_reader_wakes_when_data_arrives", "a_blocked_writer_wakes_when_space_appears", "port_argument_checks", "port_wait_many_takes_a_batch_in_order", "port_wait_many_leaves_everything_on_a_bad_buffer", "port_queue_posts_user_packets_in_order", "port_queue_checks_handles_and_rights", "port_queue_is_charged_to_the_ports_job", "a_port_reports_the_oldest_ready_first", "a_writable_channel_takes_a_maximum_message", "port_wait_levels_timeouts_and_fairness", "port_wait_blocks_until_an_object_is_ready", "port_wait_sees_socket_data_and_object_wait_works_on_a_port", "kill_a_child_blocked_in_port_wait", "socket_memory_is_bounded", "kill_needs_the_kill_right_and_nothing_else", "fetch_the_hello_image", "fetch_the_conformance_image", "abi_conformance_passes", "programs_are_refused_unless_their_abi_fits", "runtime_startup_heap_and_stdio", "a_programs_heap_grows_to_its_jobs_limit", "runtime_refuses_a_bad_startup_message", "runtime_without_a_startup_message", "runtime_io_fails_instead_of_spinning_without_wait", "launcher_spawns_a_program_from_the_boot_image", "the_process_handle_the_launcher_returns_cannot_manage", "the_launcher_refuses_bad_images_and_requests_without_leaks", "many_launcher_spawns_do_not_leak", "the_launcher_refuses_a_program_built_for_another_abi", "memfsd_serves_the_boot_image", "memfsd_tmp_is_the_only_writable_place", "memfsd_rename", "memfsd_takes_symlinks_up_to_4095_bytes", "memfsd_paths_cannot_escape_a_directory_handle", "memfsd_rights_only_shrink", "memfsd_protocol_violations", "registry_publish_open_unavailable_and_views", "memfsd_accounts_confine_a_client", "launcher_gives_each_program_its_own_account_on_memfsd", "launcher_program_accounts_nest_under_the_account_they_were_made_from", "memfsd_quotas_and_connection_limit", "memfsd_refuses_endpoints_it_cannot_serve_and_orphans", "memfsd_refuses_both_ends_of_one_channel", "memfsd_renames_under_memory_pressure_lose_nothing", "memfsd_survives_memory_pressure_from_quota_legal_clients", "memfsd_rights_are_checked_op_by_op", "memfsd_unlinked_open_files_live_until_closed", "memfsd_hands_out_programs_the_launcher_can_run", "memfsd_listing_pages_and_a_slow_client_stalls_only_itself", "memfsd_exits_when_every_client_is_gone", "a_server_is_left_running_by_a_test", "the_server_the_last_test_left_is_gone", "servers_a_test_leaves_do_not_use_up_the_cells", "syscalls_stay_fast_with_many_live_processes", "the_object_cap_is_reached_without_a_kernel_panic", "mappings_per_process_are_bounded", "queued_handles_are_charged_to_the_budget", "dead_port_bindings_vanish_at_once", "replacing_a_handle_ends_a_siblings_wait", "a_thread_killed_before_it_ran_runs_no_user_code", "kill_a_child_whose_threads_never_ran", "kill_a_child_with_blocked_and_spinning_threads", "closing_handles_early_and_kill_on_close", "kill_on_close_holds_after_the_child_took_a_self_handle", "a_thread_made_by_the_parent_faults_or_exits", "job_syscalls_check_handles_rights_and_arguments", "object_get_info_topics", "a_runaway_rt_thread_does_not_hang_the_system", "a_real_time_thread_stays_responsive_while_hogs_run_and_a_normal_one_does_not", "the_real_time_latency_check_fails_when_the_kernel_is_late", "job_limits_stop_a_process_bomb_and_usage_comes_back", "job_limits_stop_a_thread_bomb", "job_memory_limits_stop_a_hog_and_are_credited_back", "a_two_gib_vmo_committed_whole_stays_within_the_latency_bound", "the_heap_gives_memory_back_when_it_is_freed", "runtime_heap_stops_at_its_jobs_limit_after_giving_memory_back", "a_decommit_under_way_holds_off_a_second_decommit", "a_decommit_under_way_holds_off_a_set_size", "a_decommit_under_way_holds_off_a_child", "a_decommit_runs_at_the_priority_of_the_call_it_holds_off", "a_child_the_job_cannot_pay_for_is_refused_at_the_call_and_its_holes_cost_nothing", "a_touch_of_an_uncommitted_reserve_page_ends_the_toucher", "the_main_stack_grows_to_8_mib", "stack_growth_past_the_quota_ends_the_process", "a_program_with_a_64_mib_data_segment_runs", "prot_none_is_a_guard_page", "map_fixed_replace_is_atomic", "partial_munmap_gives_the_pages_back", "a_split_thread_stack_is_freed", "open_posix_fork_cases_match_the_host", "fork_children_see_a_snapshot_and_write_privately", "a_shared_anonymous_mapping_is_shared_after_fork", "fork_shares_file_offsets", "an_interrupted_file_call_resumes", "a_server_reply_to_a_timed_out_call_is_counted_as_caller_gone", "a_forked_child_and_its_parent_call_one_server_with_no_id_scheme", "a_launcher_started_program_may_fork_and_its_children_end_with_it", "a_program_lowered_to_one_process_gets_eagain_from_fork", "a_fork_bomb_stops_at_the_allowance", "a_launched_program_inherits_its_parents_limits", "a_launched_programs_job_may_not_make_a_job", "a_c_programs_mmap_is_enomem_at_its_jobs_limit", "a_c_programs_mmap_rounds_leak_no_objects", "killing_a_fork_child_leaks_nothing", "fork_in_a_threaded_process_is_refused", "a_c_program_waits_for_200_children_by_events", "two_instances_of_a_program_share_their_text", "a_c_program_passes_linux_sized_arguments", "a_strings_vmo_is_legal_tender_whatever_backs_it", "a_stalled_strings_pager_ends_with_its_client", "a_cancelled_read_request_returns_its_memory", "a_read_request_returns_what_vmo_read_gives_at_any_offset_and_length", "the_shell_charges_the_program_that_asked", "sh_reports_no_memory_when_it_cannot_watch_a_pipe", "consoled_holds_a_stalled_clients_lines_until_it_reads", "consoled_loses_no_output_to_a_spent_quota", "a_hangup_signals_the_foreground_and_the_console_waits_for_its_owner", "an_idle_shell_makes_no_system_call_for_ten_seconds", "a_background_reader_stops_with_sigttin", "a_reader_that_loses_the_terminal_stops", "a_background_writer_stops_under_tostop", "tcsetpgrp_refuses_a_group_of_another_session", "a_c_program_polls_1000_pipes_at_a_constant_cost", "a_fork_at_the_jobs_page_limit_is_enomem_and_leaves_nothing", "a_c_programs_malloc_is_null_at_its_jobs_limit_not_a_fault", "an_entry_threads_tls_block_leaves_the_list_with_it", "large_static_tls_is_per_thread", "a_rust_thread_local_is_per_thread", "a_tls_module_added_later_reaches_every_thread", "a_tls_module_under_a_refused_allocation_is_not_installed", "a_c_programs_thread_locals_are_per_thread", "pthread_create_under_a_refused_tls_allocation_fails_with_eagain", "a_handler_runs_while_its_write_waits_for_room", "an_interrupted_file_write_is_never_sent_twice", "four_nested_file_calls_in_handlers_lose_none", "ten_siglongjmps_out_of_a_blocked_read_still_hear_signals", "an_interrupt_between_netds_read_and_its_answer_loses_no_connection", "a_handler_may_allocate_while_the_heap_is_busy", "a_c_programs_blocking_calls_end_as_the_hosts_under_a_handler", "a_signal_onto_a_stack_whose_pager_is_silent_stops_only_that_thread", "fp_and_vector_registers_survive_a_handler", "a_fault_in_one_thread_leaves_the_others_running", "fork_works_with_a_signal_thread", "a_fork_inside_a_handler_returns_in_both", "a_fork_over_a_kept_call_leaves_it_to_the_parent", "a_second_signal_during_the_return_is_handled", "a_program_that_catches_nothing_has_no_signal_thread", "a_fault_in_the_signal_thread_ends_the_process", "a_c_programs_fault_handlers_are_as_the_hosts", "a_machine_filled_from_several_jobs_is_refused_at_calls_and_no_page_fails", "pressure_rises_and_falls_with_the_commit", "pressure_needs_the_resource", "a_nonpaged_job_needs_the_swap_resource", "committed_memory_beyond_ram_survives_on_swap", "swapd_death_fails_only_the_pages_on_swap", "a_fork_child_on_swap_sees_its_snapshot", "swap_attach_and_done_check_their_arguments", "thirty_two_swap_areas_attach", "a_two_gib_sparse_vmo_is_mapped_touched_and_given_back", "a_close_that_frees_a_chain_takes_interrupts_between_its_slices", "vmo_decommit_takes_windows_in_slices", "process_map_takes_windows_in_slices", "process_map_replace_takes_windows_in_slices", "process_protect_takes_windows_in_slices", "process_unmap_takes_windows_in_slices", "vmo_create_takes_windows_in_slices", "channel_write_takes_windows_in_slices", "channel_read_takes_windows_in_slices", "handle_close_takes_windows_in_slices", "process_kill_takes_windows_in_slices", "process_clone_handles_takes_windows_in_slices", "process_resume_takes_windows_in_slices", "job_kill_takes_windows_in_slices", "job_set_sched_takes_windows_in_slices", "job_set_sched_caps_the_subtree_and_no_other_thread", "vmo_decommit_and_resize_from_user_mode", "copy_on_write_children_from_user_mode", "thread_suspend_stops_a_thread_and_its_registers_can_be_read_and_written", "a_stopped_thread_can_be_sent_to_a_handler_and_back", "a_blocked_thread_runs_an_injected_handler", "stopped_at_user_rises_only_at_the_return", "job_control_and_a_signal_stop_do_not_undo_each_other", "an_at_user_stop_pending_on_a_sleeper_costs_it_no_cpu", "a_thread_gets_a_handle_to_itself", "a_thread_started_suspended_runs_only_after_resume_with_registers_written_first", "a_thread_started_suspended_and_resumed_at_once_runs", "a_thread_made_suspended_and_resumed_at_once_is_never_left_parked", "suspend_and_state_calls_check_their_arguments_and_rights", "a_handler_thread_can_make_a_faulting_store_succeed_and_retry", "a_parent_handler_can_kill_a_child_that_took_an_illegal_instruction", "a_fault_is_delivered_while_the_job_is_at_its_kernel_byte_limit", "next_reaches_the_job_channel_and_closing_the_handle_is_next", "a_process_killed_with_a_pending_exception_leaks_nothing_and_a_closed_channel_is_skipped", "a_job_channel_outlives_the_job_handles", "closing_the_channel_of_the_last_of_many_jobs_reaps_that_jobs_end", "a_pager_serves_a_vmo_to_a_reader_in_another_process", "killing_a_reader_waiting_for_a_pager_leaks_nothing", "a_pager_that_dies_fails_the_reader_with_a_pager_fault", "a_store_through_a_mapping_makes_a_pager_page_dirty_and_writeback_cleans_it", "a_pager_failure_is_a_pager_exception_and_a_supplied_page_lets_it_retry", "pager_calls_check_their_arguments", "pager_request_once_per_page_on_four_harts", "a_dead_pagers_waiters_are_answered_at_its_close", "a_full_pager_channel_is_written_when_the_pager_reads", "a_destroyed_pagers_waiters_leave", "fp_and_vector_state_round_trip_through_thread_state", "process_protect_and_range_unmap_from_user_mode", "a_write_to_a_protected_page_ends_the_process", "touching_past_a_shrunk_vmo_ends_the_process_cleanly", "a_confined_program_cannot_hold_much_uncharged_kernel_memory", "vmo_commit_charges_up_front_and_foreign_maps_need_it", "cloned_handles_keep_their_values", "a_fork_with_100000_handles_works", "a_cloned_process_is_started_with_no_bootstrap_and_holds_its_parents_handle_values", "a_private_writable_child_of_a_read_only_stranger_vmo", "a_child_job_cannot_exceed_its_parent_or_borrow_from_a_sibling", "job_kill_ends_every_process_below_and_forbids_more", "jobs_do_not_leak", "the_machine_topic_reads_ram_and_the_commit", "a_job_without_a_page_limit_reads_the_machines_commit", "dma_runs_are_allocated_and_freed_repeatedly", "a_refused_process_start_changes_nothing_and_can_be_retried", "thread_interrupt_argument_errors", "thread_interrupt_ends_an_object_wait", "thread_interrupt_ends_a_port_wait", "thread_interrupt_ends_a_futex_wait", "thread_interrupt_ends_a_channel_call", "thread_interrupt_before_the_wait_is_not_lost", "thread_interrupt_is_not_taken_by_a_poll", "thread_interrupt_waits_for_a_wait_that_would_block", "thread_interrupt_polls_leave_the_flag_on_every_wait", "thread_interrupt_is_taken_once", "a_pending_register_write_slows_only_its_own_thread", "an_interrupt_reaches_a_quiet_futex_sleeper_on_another_hart", "a_suspended_waiter_takes_no_global_lock", "thread_priority_is_bounded_by_the_job", "page_tables_are_charged_to_the_job", "thread_stacks_are_charged_to_the_job_and_credited_back", "thousands_of_threads_come_and_go", "kernel_stack_slots_are_trimmed_when_idle", "stream_buffers_are_charged_to_the_client", "a_client_at_quota_stalls_only_itself", "a_pair_at_the_jobs_limit_is_refused_at_creation", "a_writer_at_the_readers_quota_waits_for_its_read", "one_socket_two_one_shot_bindings", "stream_pipe_numbers", "bystander_cost_of_sleeping_bindings", "a_dead_client_frees_everything", "a_bad_stream_handle_is_refused", "stream_budgets_with_256_objects_and_192_kib", "random_service_gives_seeded_distinct_bytes", "rng_seeds_through_the_iommu", "c_sockets_over_the_stack", "net_epoll_is_the_hosts_in_a_c_program", "net_fetch_from_a_host_server", "net_httpd_for_the_host", "net_streams_over_loopback", "net_stream_quotas_and_bad_handles", "net_a_stream_option_the_stack_refuses_fails", "net_a_linger_reset_needs_no_drain_of_the_endpoint_channel", "net_a_plain_write_on_a_stream_endpoint_channel_is_a_violation", "netd_refuses_a_socket_pair_that_carries_rights", "net_stream_buffers_grow_and_come_back", "net_tcp_echo_for_the_host", "net_tcp_to_the_host_server", "net_tcp_churn", "net_streams_survive_a_stack_restart", "net_ping_round_trip_is_measured", "net_faults_are_survived", "net_clients_are_confined", "net_children_restart", "net_device_cannot_write_the_transmit_pool", "net_dhcp_configures_the_interface", "net_udp_echo_through_hostfwd", "net_accept_is_a_call_and_the_bit_says_when", "net_udp_is_the_hosts_in_a_c_program", "a_stranger_cannot_fill_a_connected_udp_socket", "a_send_to_a_closed_port_is_connection_refused_at_the_next_call", "two_threads_and_two_handles_see_one_reset", "a_clean_end_is_never_taken_for_a_reset", "so_error_is_taken_once", "a_lingering_close_waits_for_the_peer_and_leaves_another_holder_alone", "a_stack_that_dies_resets_every_connection", "a_blocking_read_that_sleeps_makes_no_port", "a_fin_raised_after_the_shutdown_is_taken_for_a_reset", "a_listener_waits_for_the_bit_and_nothing_else", "an_edge_triggered_listener_hears_every_arrival", "four_processes_accept_from_one_listener_and_lose_none", "four_processes_accept_connections_whose_clients_wrote_and_closed", "a_child_finishes_its_parents_connection", "a_child_that_exits_leaves_the_parents_connection_alone", "an_exec_ed_program_serves_an_inherited_listener", "an_inetd_style_program_is_served_by_the_connection_at_0_1_and_2", "a_pre_forked_echo_server_serves_every_client_once", "two_processes_receive_from_one_udp_socket_without_spinning", "a_connected_udp_socket_sends_to_the_peer_another_process_gave_it", "after_a_fork_a_call_that_finds_its_data_makes_no_more_system_calls", "a_receive_blocked_here_ends_when_another_process_shuts_the_read_half", "a_started_program_sends_on_a_connected_datagram_socket_with_no_address", "an_accepter_that_dies_after_the_match_loses_no_connection", "a_refused_accept_leaves_the_connection_waiting", "a_lingering_close_after_a_clean_finish_does_not_wait", "a_reset_after_the_fin_leaves_the_bytes_and_a_clean_end", "a_signal_ends_a_blocked_recv_accept_and_connect_with_eintr", "net_a_stream_at_its_clients_quota_resumes_when_the_client_reads", "net_a_client_at_a_spent_limit_keeps_its_stream", "net_static_config_and_ping_the_gateway", "net_ping_and_netinfo_run_as_programs", "net_driver_attaches_and_exchanges_a_frame", "a_process_ending_with_spawned_threads_leaks_nothing", "thread_spawn_starts_with_the_documented_state", "thread_spawn_into_another_process_provisions_the_stack_there", "the_stack_arena_is_the_kernels", "thread_spawn_error_cases", "thread_spawn_gives_every_stack_back", "thread_spawn_stacks_are_bounded_by_the_commit_and_reused", "thread_spawn_takes_a_128_mib_stack", "a_stack_longer_than_a_slice_is_built_and_freed_in_slices", "thread_spawn_takes_windows_in_slices", "two_thousand_threads_live", "a_call_that_waited_for_a_page_is_refused_only_with_nothing_done", "a_call_asleep_on_its_pager_holds_nothing_that_grows_with_the_threads", "threads_until_the_commit_runs_out_get_no_memory", "user_memory_is_refused_before_the_kernel_runs_dry", "ten_thousand_threads_leak_nothing", "a_job_limits_how_many_jobs_may_exist_below_it", "job_quotas_stop_an_object_and_an_ipc_hog_and_everything_comes_back", "job_create_sees_the_credit_of_a_job_closed_just_before", "threads_left_behind_when_init_exits", "no_kernel_thread_survives_init", "no_process_or_vmo_survives_init",
    # the sockets epic (OQ8): tests the harness must see pass
    "a_plain_pair_refuses_rights",
    "a_socket_carries_a_handle_at_its_place_in_the_stream",
    "socket_shutdown_read_half",
    "socket_set_watermark_gates_readable_and_checks_its_arguments",
    "object_wait_bytes_checks_its_arguments_and_waits_at_its_own_count",
    "two_threads_asleep_with_different_counts_are_woken_each_at_its_own_count",
    "a_writer_sizes_the_queue_its_writes_fill",
    "a_full_ring_refuses_the_write_and_a_record_leaving_raises_writable",
    "rights_never_read_are_closed_with_the_end",
    "a_socket_queued_in_itself_through_its_own_rights_is_collected",
    "a_c_program_uses_unix_sockets_as_linux_does",
    "a_c_program_passes_descriptors_over_unix_sockets_as_linux_does",
    "handles_never_received_are_closed",
    "four_processes_accept_from_one_unix_listener",
    "unixd_commits_whole_and_a_killed_holder_leaves_a_consistent_record",
    "unixd_keeps_a_record_and_hands_its_claim_in_turn",
    "unixd_keeps_handles_and_refuses_what_is_not_theirs",
    "unixd_parked_states_are_charged_to_the_maker_not_the_server",
    "a_unix_stream_moves_a_mebibyte_with_no_message_to_a_server",
    "a_connect_to_a_full_listener_waits_for_an_accept",
    "a_directory_without_create_refuses_a_bind",
    "open_of_a_socket_node_is_enxio",
    "net_a_c_program_uses_vectors_messages_and_peek_as_linux_does",
    "net_a_client_that_shut_read_and_closed_resets_what_the_peer_sends_next",
    "a_large_receive_buffer_fills_past_64_kib",
    "a_nonblocking_pipe_write_is_all_or_eagain",
    "a_socket_node_outlives_its_owner_and_refuses",
    "a_listener_passed_to_a_worker_accepts",
    "a_shared_description_sent_into_its_own_queue_is_collected",
    "a_socket_queued_in_itself_is_collected",
    "a_ring_peer_that_dies_wakes_the_sleeper_through_the_same_binding",
    "what_a_holder_does_to_a_socket_after_fork_is_seen_by_the_other",
    "a_job_in_the_default_confined_namespace_uses_the_sessions_run",
    "a_program_in_a_new_scope_has_a_run_of_its_own",
    "the_next_program_on_a_terminal_reads_what_follows_the_end_of_file_byte",
]

# Tests that only make sense for the fixed-priority class: a kernel booted with the
# round-robin class must pass everything else.
PRIORITY_ONLY = {
    "higher_priority_runs_at_once_on_spawn", "wake_many_makes_every_waiter_runnable_before_any_runs", "lower_priority_waits_for_higher",
    "set_priority_takes_effect", "realtime_thread_stays_responsive_under_load",
    "the_latency_test_can_fail",
    # (the controls need a starved low-priority thread: round-robin gives it a slice)
    "a_call_lends_its_priority_to_the_server", "a_net_request_lends_its_priority_to_the_stack", "pi_futex_bounds_inversion",
}
TEST = re.compile(r"^##TEST (\S+) (PASS|FAIL)(?: (.*))?$")
DONE = re.compile(r"^##DONE pass=(\d+) fail=(\d+)$")
BOOT = re.compile(r"^##BOOT (\S+) (\S+)$")
# `##BENCH <name> <decimal value> <unit>` (SCHED-SMP-SPEC 6.1, amends OD28): measurements, not verdicts. A
# well-formed line is kept for `OS_BENCH` (a TSV the run appends to); a malformed one fails the boot like any other
# malformed `##` line.
BENCH = re.compile(r"^##BENCH (\w+) (\d+) ([\w/]+)$")
LAST_BENCH = []
# T284: `##HOSTSTALL <t> <ms>`, the harness's own line for each stall of the injector (`OS_HOST_STALL`, scripts/host_stall.py), and
# `##PAUSE <test> hart <h> late <us> us`, the guest's line for a window of a timing test that a pause covered (re-sampled). A boot with the
# injector must show at least one stall, and its guest must have seen one (`a_host_stall_is_seen_by_the_guest`).
HOSTSTALL = re.compile(r"^##HOSTSTALL (\d+\.\d{3}) (\d+\.\d{3})$")
PAUSE = re.compile(r"^##PAUSE (\w+) hart (\d+) late (\d+) us$")
# T287 (T167): `##SLOW <test> <what>`, a test's record of something that came late but did not fail it (a thread not yet running at 300
# ticks, with where it waited): a passing boot prints it as a note, so the next occurrence is read from any log, not only a failing one.
SLOW = re.compile(r"^##SLOW (\w+) (.+)$")
LAST_HOSTSTALLS = []
HOST_STALL_TEST = "a_host_stall_is_seen_by_the_guest"
# `## iommu: fault cause=<decimal> dev=<bb:dd.f> iova=0x<hex> <read|write|exec|none>` (IOMMU-SPEC 7.2) and `## iommu: fence timeout dev=<bb:dd.f>`
# (6.4; `dev=none` for a fence of no one device): the IOMMU's console lines. Kept for the checks after the run; any other `## iommu:`
# line is malformed.
IOMMU_FAULT = re.compile(r"^## iommu: fault cause=(\d+) dev=([0-9a-f]{2}:[0-9a-f]{2}\.[0-7]) iova=0x([0-9a-f]+) (read|write|exec|none)$")
IOMMU_FENCE = re.compile(r"^## iommu: fence timeout dev=([0-9a-f]{2}:[0-9a-f]{2}\.[0-7]|none)$")
LAST_IOMMU_FAULTS = []
LAST_IOMMU_FENCES = []
# `kernel: iommu version=<major>.<minor> mode=<mode read back> caps=0x<hex>[ handover=<mode>]` (IOMMU-SPEC 2.5): the boot line
IOMMU_BOOT = re.compile(r"^kernel: iommu version=(\d+)\.(\d+) mode=(\S+) caps=0x([0-9a-f]+)(?: handover=(\S+))?$", re.M)
# The bus address of the function the harness puts behind the IOMMU (`-device virtio-rng-pci,...,addr=0x4`, in `run`)
IOMMU_TEST_DEV = "00:04.0"
# IOMMU8, IOMMU9: the PCI functions of every boot, in one table (the command line and the check of `devmgr`'s lines both come from
# it): (slot, QEMU device, vendor:device, what `pci_device` adds, claimable). PCI slots are stable: the
# suite names the same slots (`IOMMU_TEST_SLOT`, `PCI_BLK_SLOT`, `PCI_BLK2_SLOT`). Every virtio function goes through `pci_device`,
# which adds `iommu_platform=on` (without it QEMU's virtio device bypasses the IOMMU: IOMMU-SPEC 15.1 L1) and `disable-legacy=on`, and
# never `vectors=0`: QEMU's defaults give each its MSI-X table (IOMMU0 item 13). The block functions are pinned to one queue: QEMU
# gives virtio-blk-pci one queue per hart by default and one MSI-X vector more, so its table would otherwise change with OS_SMP.
# The four devices on one machine (IOMMU9, the bus move): two disks, the network and the entropy source (also the IOMMU tests'
# function), every one a virtio function behind the IOMMU. No device that reads or reports memory at a physical address is put on a
# test machine (IOMMU-SPEC amendment 2026-11-27 part 2, L7; OD175): `refused_devices.refuse` turns away a command line that names one. The
# network function is `netdrv`'s (IOMMU11); it is on QEMU's user network when the boot has the network (`pci_devices`), else it has no
# backend (the suite's PCI tests still list and claim it). The disks (IOMMU10) are the scratch disk and the
# second disk, writable, which `blkd` drives through `devmgr`'s claim; OS_DISK=0 leaves both off (`pci_devices`). The second disk has a
# queue of 4 entries (`queue-size=4`; QEMU takes a power of two, and `blkd` asks for 8): IOL4, a driver takes the device's size when it is
# smaller than its own, so every suite test on that disk (`DiskRig`, which opens device 1) runs `blkd` on the smallest queue one request
# (three descriptors) fits.
PCI_DEVICES = [
    (4, "virtio-rng-pci", "1af4:1044", "", True),
    (5, "virtio-blk-pci", "1af4:1042", ",drive=pd0,num-queues=1", True),
    (6, "virtio-blk-pci", "1af4:1042", ",drive=pd1,num-queues=1,queue-size=4", True),
    (7, "virtio-net-pci", "1af4:1041", ",mac=52:54:00:12:34:57,romfile=", True),
]
PCI_DISK_SLOTS = (5, 6)
# T286 (T44): the fault disks, on bus 0 in the kernel-only boot (`OS_SHARD=k`) with the disks: at slot 8 a read-only disk of 1 MiB
# (`readonly=on`: the device offers VIRTIO_BLK_F_RO) whose reads of sector RO_BAD_SECTOR fail with EIO (QEMU's `blkdebug`), and at
# slot 9 a disk throttled to 2 KiB/s (QEMU's block throttling: a request right after another waits about four seconds, past
# `blkd`'s two, without stalling the emulator; a reset drains a throttled request at once). `blk_reports_read_only_io_errors_and_timeouts`
# drives them. Only there: a System test (the volume manager, a session) would probe the throttled disk and pay its seconds.
PCI_FAULT_DISKS = [
    (8, "virtio-blk-pci", "1af4:1042", ",drive=pd2,num-queues=1", True),
    (9, "virtio-blk-pci", "1af4:1042", ",drive=pd3,num-queues=1", True),
]
RO_BAD_SECTOR = 64
SLOW_DISK_BPS = 2048


# IOMMU11: the network function's backend and address when the boot has the network (`net_on`): QEMU's user network `n0`
# (`net_args`). Without it the function is still there, with no backend and another MAC.
PCI_NET_SLOT = 7
PCI_NET_EXTRA = ",netdev=n0,mac=52:54:00:12:34:56,romfile="


def net_on():
    """Whether this boot has the network (S8): not with OS_NET=0, and not in the shards without network tests (`a`, `c`, `k`)."""
    return os.environ.get("OS_NET") != "0" and SHARD not in ("a", "c", "d", "f", "g", "h", "i", "j", "k", "m", "x")


def pci_devices():
    """PCI_DEVICES as this boot has them: without the disks when OS_DISK=0 (the no-disk boot: no disk on either bus), and the
    network function on QEMU's user network when the boot has it (IOMMU11: virtio-net-pci is the only network device)."""
    devs = PCI_DEVICES
    if os.environ.get("OS_DISK") == "0":
        devs = [d for d in devs if d[0] not in PCI_DISK_SLOTS]
    elif fault_disks_on():
        devs = sorted(devs + PCI_FAULT_DISKS)
    if net_on():
        devs = [(s, m, i, PCI_NET_EXTRA if s == PCI_NET_SLOT else e, c) for s, m, i, e, c in devs]
    return devs


# The host bridge QEMU puts at 00:00.0, which `devmgr` lists too (not claimable).
PCI_HOST_BRIDGE = ("00:00.0", "1b36:0008")
# The bus address of the block function (`pci_virtio_*` tests).
PCI_BLK_DEV = "00:05.0"
# `## devmgr: pci <bb:dd.f> <vendor>:<device> class=<cccccc> <claimable | not-claimable <why> | refused <why>>`, then
# `## devmgr: pci functions=<n>` (one enumeration), and `## devmgr: pci <bb:dd.f> reset failed <what>` (a reset that did not complete)
# or `teardown failed <what>` (a domain that could not be destroyed), or `claim failed <what>` (a claim refused or undone: allowed only for
# a function PCI_DEVICES says is not claimable, which the suite's refusal checks ask for, and for the refusals for room NO_ROOM_CLAIMS names).
# A process's `##` line reaches the console as `user: ##...` (the kernel's prefix, so that no program can forge a kernel line).
DEVMGR_PCI = re.compile(r"^user: ## devmgr: pci (?:([0-9a-f]{2}:[0-9a-f]{2}\.[0-7]) (?:([0-9a-f]{4}:[0-9a-f]{4}) class=([0-9a-f]{6}) "
                        r"(claimable|not-claimable|refused)(?: (.+))?|(reset|teardown|claim) failed (.+))|functions=(\d+))$")
LAST_DEVMGR_PCI = []
# The index in LAST_DEVMGR_PCI of each line -> the test it was printed in (the first `##TEST` line after it); a line after the last has none.
LAST_DEVMGR_TEST = {}
NET_PCI_IDS = "1af4:1041"
RNG_PCI_IDS = "1af4:1044"
# The claims that a test makes `devmgr` refuse for room, on purpose: test -> (the functions, the lines' ends, the most lines or None). A
# line outside its own test, of another function, or that failed for another reason (no ` (no room)`) is a failure.
# FA9: the first leaves `netsup`'s job no page, so the network function's re-claim cannot make its domain: at most one line for each of the
# re-claims it can reach (at the driver's own exit, at the stack's restart, and at the restart the test asks for with still no room).
# FA8: the second caps `devmgr`'s own job's kernel bytes 256 bytes higher at a time until a claim of the entropy function and a re-claim
# of the network function are made, so what is refused is what `devmgr` makes for itself (how many steps that is follows the kernel's
# object sizes: no count), and the test fails unless both are made in the end. Its last step fills `devmgr`'s heap, where the claim's own
# lists may be what is refused (`NoMemory`). A step charged to the driver's job (the domain, DMA, vectors) is not listed: it can be refused
# only if `devmgr`'s handle table has to grow during a sweep, which it does not; such a line is for someone to look at.
NO_ROOM_CLAIMS = {
    "net_a_restart_refused_for_memory_leaves_netsup_running": ({NET_PCI_IDS}, {"Domain (no room)"}, 3),
    "request_daemons_out_of_memory_refuse_and_live": ({RNG_PCI_IDS, NET_PCI_IDS}, {
        "the BAR VMO (no room)", "the claimant's domain handle (no room)", "an interrupt handle (no room)", "NoMemory (no room)"}, None),
}


def fault_disks_on():
    """Whether this boot has the fault disks (PCI_FAULT_DISKS): the kernel-only boot with the disks and the PCI functions, not under
    record and replay (blkreplay reads its image node directly, so a drive's throttle would not apply, and the throttle's timers run
    on the host's clock, which replay does not reproduce)."""
    return (SHARD == "k" and os.environ.get("OS_DISK") != "0" and os.environ.get("OS_PCI_TEST") != "0"
            and not os.environ.get("OS_RECORD") and not os.environ.get("OS_REPLAY"))


def disk_throttle(name):
    """QEMU throttling options for drive `name` asked for by hand (T286): `OS_DISK_THROTTLE=<drive>:<options>[;<drive>:<options>]`,
    e.g. `OS_DISK_THROTTLE=pd1:iops-total=20` makes the second disk a slow one (`throttling.<option>` on its `-drive`), to show a
    budget that a slow device overruns. Not used by any gate."""
    out = ""
    if os.environ.get("OS_DISK_THROTTLE") and (os.environ.get("OS_RECORD") or os.environ.get("OS_REPLAY")):
        sys.exit("OS_DISK_THROTTLE does not work under record and replay (blkreplay bypasses a drive's throttle, and its timers "
                 "run on the host's clock)")
    for part in filter(None, os.environ.get("OS_DISK_THROTTLE", "").split(";")):
        drive, _, opts = part.partition(":")
        if not opts or not re.fullmatch(r"pd[0-3]", drive):
            sys.exit(f"OS_DISK_THROTTLE={os.environ['OS_DISK_THROTTLE']!r}: want <pd0..pd3>:<option>=<value>[,...][;...]")
        if drive == name:
            out += "".join(f",throttling.{o}" for o in opts.split(",") if o)
    return out


def pci_device(slot, model, extra):
    """The one way a PCI function gets on the command line (see PCI_DEVICES): a virtio function behind the IOMMU."""
    return ["-device", f"{model},iommu_platform=on,disable-legacy=on,addr={slot:#x}{extra}"]


def pci_args():
    """The PCI functions of this boot (`pci_devices`) and the disks' drives: the scratch disk at 00:05.0 and the second disk at
    00:06.0 (with `OS_PCI_TEST=0`, none: the no-IOMMU boot). Under record and replay the drives go through QEMU's `blkreplay` filter,
    which block devices need in that mode."""
    if os.environ.get("OS_PCI_TEST") == "0":
        return []
    drive = []
    if os.environ.get("OS_DISK") != "0":
        disks = [("pd0", f"file={scratch_disk()},format=raw", ""), ("pd1", f"file={second_disk()},format=raw", "")]
        if fault_disks_on():
            disks += [("pd2", f"driver=raw,file.driver=blkdebug,file.config={blkdebug_rules()},file.image.driver=file,"
                              f"file.image.filename={read_only_disk()},readonly=on", ""),
                      ("pd3", f"file={slow_disk()},format=raw", f",throttling.bps-total={SLOW_DISK_BPS}")]
        for name, spec, top in disks:
            # (`top`: the throttle, on the drive the device sees; there is none under record and replay: `fault_disks_on`,
            # `disk_throttle`)
            top += disk_throttle(name)
            if os.environ.get("OS_RECORD") or os.environ.get("OS_REPLAY"):
                ro = ",readonly=on" if "readonly=on" in spec else ""
                drive += ["-drive", f"{spec},if=none,id={name}-direct",
                          "-drive", f"driver=blkreplay,if=none,image={name}-direct,id={name}{ro}"]
            else:
                drive += ["-drive", f"{spec},if=none,id={name}{top}"]
    return drive + [a for slot, model, _, extra, _ in pci_devices() for a in pci_device(slot, model, extra)]


def devmgr_pci_problems():
    """Every enumeration `devmgr` printed lists exactly the functions the command line put on bus 0 (and the host bridge); each
    function PCI_DEVICES says is claimable is, and reported its MSI-X table (`msix=<entries>`, at least one); a function PCI_DEVICES
    says is not claimable is listed so for want of MSI-X; no reset or teardown failed."""
    found, current = [], []
    want = {PCI_HOST_BRIDGE[0]: PCI_HOST_BRIDGE[1]}
    claimable = set()
    ids_of, no_room = {}, {}
    if os.environ.get("OS_PCI_TEST") != "0":
        want.update({f"00:{slot:02x}.0": ids for slot, _, ids, _, _ in pci_devices()})
        claimable = {f"00:{slot:02x}.0" for slot, _, _, _, c in pci_devices() if c}
        ids_of = {f"00:{slot:02x}.0": ids for slot, _, ids, _, _ in pci_devices()}
    for i, m in enumerate(LAST_DEVMGR_PCI):
        if m[7] is not None:  # an enumeration's last line
            got = {bdf: ids for bdf, ids, _, _, _ in current}
            if got != want or len(current) != int(m[7]):
                found.append(f"devmgr listed {sorted(got.items())}, the command line has {sorted(want.items())}")
            for bdf, ids, _, verdict, why in current:
                if bdf in claimable:
                    if verdict != "claimable":
                        found.append(f"devmgr: {bdf} {ids} is {verdict} {why or ''}: it should be claimable")
                    elif not re.match(r"msix=[1-9]\d*( table-with-registers)?$", why or ""):
                        found.append(f"devmgr: {bdf} {ids} is claimable without reporting its MSI-X table ({why!r})")
                elif bdf != PCI_HOST_BRIDGE[0] and (verdict, why) != ("not-claimable", "no MSI-X capability"):
                    found.append(f"devmgr: {bdf} {ids} is {verdict} {why or ''}: a function without MSI-X is not claimable")
            current = []
        elif m[5] == "claim":
            test = LAST_DEVMGR_TEST.get(i)
            functions, ends, most = NO_ROOM_CLAIMS.get(test, ((), (), None))
            if ids_of.get(m[0]) in functions and m[6] in ends:
                no_room[test] = no_room.get(test, 0) + 1
                if most is None or no_room[test] <= most:
                    continue
            if m[0] in claimable:
                found.append(f"devmgr: a claim of {m[0]} failed: {m[6]}")
        elif m[5] is not None:
            found.append(f"devmgr: {m[0]} {m[5]} failed: {m[6]}")
        else:
            current.append((m[0], m[1], m[2], m[3], m[4]))
    if current:
        found.append("devmgr printed PCI functions without the closing 'functions=' line")
    return found
# IOMMU10: the suite's tests that make the IOMMU fault on purpose (a device aimed outside its domain, an ungranted or forged message,
# a function with no domain at all). Every other test must take none, and nothing between the tests may either: the suite prints
# `iofaults: <test> <n>` for each test that saw any and `iofaults: suite <n>` for the whole run.
DELIBERATE_FAULT_TESTS = {
    "iommu_is_on_and_denies_by_default",
    "iommu_denies_messages_by_default",
    "iodomain_maps_exactly_what_was_granted",
    "iodomain_unmap_stops_the_device",
    "iodomain_faults_reach_the_supervisor",
    "iodomain_outlives_its_makers",
    "msi_ungranted_vector_faults",
    "msi_forgery_faults",
    "msi_revoke_stops_the_vector",
    "msi_destroy_revokes_every_vector",
    "iodomain_destroy_terminates",
    "device_worker_is_not_starved",
    "device_teardown_is_off_other_calls",
    "pci_virtio_outside_its_mapping_faults",
    "pci_driver_cannot_forge_through_devmgr",
    "blk_driver_cannot_reach_outside",
    "net_device_cannot_write_the_transmit_pool",
    # IOMMU12: the hostile-driver matrix's device and message rows (the wrong-data-word row faults by design not at all)
    "hostile_dma_at_a_kernel_address",
    "hostile_dma_at_another_process_frame",
    "hostile_dma_at_another_device_buffer",
    "hostile_dma_at_another_device_bar",
    "hostile_dma_at_an_interrupt_file",
    "hostile_dma_one_page_past_its_buffer",
    "hostile_dma_through_a_read_only_mapping",
    "hostile_dma_after_its_own_unmap",
    "hostile_dma_after_the_domain_is_destroyed",
    "hostile_dma_after_its_supervisor_died",
    "hostile_msi_at_another_device_vector",
    "hostile_msi_at_the_inter_hart_identity",
    "hostile_msi_at_the_iommu_identity",
    "hostile_msi_on_an_ungranted_vector",
    "hostile_msi_after_the_vector_is_revoked",
    "dma_survives_a_dead_supervisor",
}


def iofault_problems(text, tests_run):
    """The suite's `iofaults:` lines: faults only in DELIBERATE_FAULT_TESTS, and the suite's total is their sum (none between tests).
    A boot whose suite did not finish has no total, and says nothing here (its failure is reported elsewhere)."""
    per, total = {}, None
    for l in text.split("\n"):
        m = re.match(r"^iofaults: (\S+) (\d+)$", l)
        if m and m[1] == "suite":
            total = int(m[2])
        elif m:
            per[m[1]] = int(m[2])
    if total is None:
        # (a suite that reached its end always says its total: a missing line must not switch the check off)
        if re.search(r"^init: \d+ of \d+ user tests failed$", text, re.M):
            return ["the suite finished without its 'iofaults: suite <n>' line"]
        return []
    found = [f"IOMMU faults in {n} ({c}), which does not fault on purpose" for n, c in per.items()
             if n not in DELIBERATE_FAULT_TESTS]
    if total != sum(per.values()):
        found.append(f"IOMMU faults outside any test: the suite saw {total}, its tests {sum(per.values())}")
    return found


# `##FF <name>=<value> ...` (T189): what the kernel understood of an `ff=` boot argument (test builds), so a run meant to start counters near their end cannot pass on a typo
LAST_FF = []


LAST_DISK = [None]
LAST_DISK2 = [None]


# Which test of the suite writes which sectors of the scratch disk: a boot that runs only a slice of the Kernel tests (OS_KSLICE) leaves the sectors of a test it
# does not run at zero, so `check_disk` expects zeros there (the red gate 50457297198: the part-2 jobs found zeros at 9000, the pattern the kill-mid-write test writes).
DISK_OWNERS = [
    (lambda s, last: 100 <= s < 228 or s == last or 8024 <= s < 8040, "blk_round_trip"),
    (lambda s, last: 4000 <= s < 4064 or 5000 <= s < 5016, "blk_driver_restart"),
    (lambda s, last: 9000 <= s < 9016 or 9100 <= s < 9116 or s == 9200, "blk_driver_killed_mid_write"),
    (lambda s, last: s == 9300, "blk_driver_cannot_reach_outside"),
]


def disk_owner(s, last):
    """The test that writes sector `s` of the scratch disk (None: none does)."""
    return next((t for f, t in DISK_OWNERS if f(s, last)), None)


def check_disk(path):
    """The independent oracle for the block-driver tests (T44): after QEMU exits, look at the image
    itself. Expected (see `blk_round_trip`, `blk_driver_restart`, `blk_driver_killed_mid_write` and
    `blk_driver_cannot_reach_outside` in init/src/bin/suite.rs): sector 0 untouched; sectors 100..227,
    4000..4063, 7000..7031 (zeros too in the kernel-only boot, which does not run the devmgr test),
    9000..9015, 9100..9115 and the last sector hold pattern(s, i) = (s*31 + i*7 + 5) mod 256 (9300 that
    or zeros: the hostile requests aimed at it moved what the IOMMU refused);
    sectors 5000..5015 hold zeros or the in-flight write's data ((j*13 + 1) mod 256 at byte j of the
    8 KiB); sector 9200 holds (i*17 + 9) mod 256 (the write whose buffer's handles were closed); blocks
    1003 and 1004 (sectors 8024..8039) hold byte j mod 253 and j mod 241 (the block `blk_ring_round_trip`
    wrote by a call, and the one `blk_ring_by_hand` wrote through the ring); every
    other sector is zero. Returns problems."""
    SECTORS = 16 * 1024 * 2
    try:
        data = open(path, "rb").read()
    except OSError as e:
        return [f"the scratch disk is unreadable: {e}"]
    if len(data) != SECTORS * 512:
        return [f"the scratch disk changed size: {len(data)}"]
    found = []
    pat = lambda s: bytes((s * 31 + i * 7 + 5) & 0xFF for i in range(512))
    zero = bytes(512)
    for s in range(SECTORS):
        got = data[s * 512:(s + 1) * 512]
        owner = disk_owner(s, SECTORS - 1)
        if owner is not None and not in_slice(owner):
            want = [zero]  # (its test is in another slice of this run: nothing wrote here)
        elif s == 0:
            want = [bytes((i * 7 + 3) & 0xFF for i in range(512))]
        elif 7000 <= s < 7032 and SHARD == "k":
            want = [pat(s), zero]
        elif s == 9300:  # (the real driver's data, or the zeros of a transfer the IOMMU refused)
            want = [pat(s), zero]
        elif (100 <= s < 228 or 4000 <= s < 4064 or 7000 <= s < 7032 or 9000 <= s < 9016 or 9100 <= s < 9116
              or s == SECTORS - 1):
            want = [pat(s)]
        elif s == 9200:
            want = [bytes((i * 17 + 9) & 0xFF for i in range(512))]
        elif 8024 <= s < 8032:  # (`blk_ring_round_trip`: block 1003, written by a call)
            want = [bytes(((s - 8024) * 512 + i) % 253 for i in range(512))]
        elif 8032 <= s < 8040:  # (`blk_ring_by_hand`: block 1004, written through the ring)
            want = [bytes(((s - 8032) * 512 + i) % 241 for i in range(512))]
        elif 5000 <= s < 5016:
            j = (s - 5000) * 512
            want = [zero, bytes(((j + i) * 13 + 1) & 0xFF for i in range(512))]
        else:
            want = [zero]
        if got not in want:
            found.append(f"disk sector {s} holds unexpected data (first bytes {got[:4].hex()})")
            if len(found) >= 5:
                break
    return found


def c_transcript_problems(text):
    """Build `libc/tests/c/transcript.c` with the host's compiler and libc, run it, and compare its
    output with what the guest printed between the `s7:` markers (lines `c|...`). The host's libc is
    the oracle for ours."""
    import tempfile
    lines = text.split("\n")
    if "s7: c transcript begins" not in lines or "s7: c transcript ends" not in lines:
        return ["the C transcript test did not run to the end"]
    a, b = lines.index("s7: c transcript begins"), lines.index("s7: c transcript ends")
    got = [l[2:] for l in lines[a + 1:b] if l.startswith("c|")]
    src = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "libc", "tests", "c", "transcript.c")
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "transcript_host")
        try:
            # (run in the scratch directory: the program's files are relative to it)
            cc = subprocess.run(["cc", "-O1", "-pthread", "-o", exe, src, "-lm"], capture_output=True, text=True)
            if cc.returncode != 0:
                return ["could not build the host oracle: " + cc.stderr[-300:]]
            run_ = subprocess.run([exe], capture_output=True, text=True, timeout=30, cwd=d)
        except (OSError, subprocess.TimeoutExpired) as e:
            return [f"the host oracle for the C transcript did not run: {e}"]
    want = run_.stdout.split("\n")
    if want and want[-1] == "":
        want.pop()
    if got and got[-1] == "":
        got.pop()
    if got == want:
        return []
    for i, (g, w) in enumerate(zip(got, want)):
        if g != w:
            return [f"C transcript line {i + 1} differs: guest {g!r}, host {w!r}"]
    return [f"C transcript length differs: guest {len(got)} lines, host {len(want)}"]


def lua_transcript_problems(text):
    """Build Lua from `third_party/lua` with the host's compiler (same sources, same settings
    header) and run `tests/lua/s7.lua` with it; the guest's transcript (lines `lua|...` between the
    `s7: lua transcript` markers) must be byte-identical. Compared after escaping every byte outside
    printable ASCII as \\xNN on both sides (the console shows only printable ASCII)."""
    import glob
    import shutil
    import tempfile
    lines = text.split("\n")
    if "s7: lua transcript begins" not in lines or "s7: lua transcript ends" not in lines:
        return ["the Lua script test did not run to the end"]
    a, b = lines.index("s7: lua transcript begins"), lines.index("s7: lua transcript ends")
    got = [l[4:] for l in lines[a + 1:b] if l.startswith("lua|")]
    root = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..")
    srcs = sorted(f for f in glob.glob(os.path.join(root, "third_party", "lua", "src", "*.c"))
                  if not f.endswith("luac.c"))
    conf = os.path.join(root, "third_party", "lua", "os_lua.h")
    script = os.path.join(root, "tests", "lua", "s7.lua")
    with tempfile.TemporaryDirectory() as d:
        exe = os.path.join(d, "lua_host")
        try:
            cc = subprocess.run(["cc", "-O1", "-w", "-include", conf, "-o", exe, *srcs, "-lm"],
                                capture_output=True, text=True)
            if cc.returncode != 0:
                return ["could not build the host Lua: " + cc.stderr[-300:]]
            # (run in the scratch directory: the script's files are relative to it)
            # (a short relative path: Lua abbreviates long chunk names in error messages, and the
            # script replaces its own name in the transcript)
            shutil.copy(script, os.path.join(d, "s7.lua"))
            run_ = subprocess.run([exe, "s7.lua"], capture_output=True, timeout=60, cwd=d)
        except (OSError, subprocess.TimeoutExpired) as e:
            return [f"the host Lua did not run: {e}"]
    if run_.returncode != 0:
        return ["the host Lua failed: " + run_.stderr.decode(errors="replace")[-300:]]
    def esc(line):  # the guest prints printable ASCII as is and everything else as \\xNN
        return "".join(chr(c) if 32 <= c < 127 else "\\x%02x" % c for c in line)[:2000 - 4]
    want = [esc(l) for l in run_.stdout.split(b"\n")]
    if want and want[-1] == "":
        want.pop()
    if got and got[-1] == "":
        got.pop()
    if got == want:
        return []
    for i, (g, w) in enumerate(zip(got, want)):
        if g != w:
            return [f"Lua transcript line {i + 1} differs: guest {g!r}, host {w!r}"]
    return [f"Lua transcript length differs: guest {len(got)} lines, host {len(want)}"]


def scratch_disk():
    """A 16 MiB raw image whose sector 0 holds a known pattern (byte i = (i * 7 + 3) mod 256), so a
    driver that "reads" zeroes is visible (S6-SPEC section 6). A fresh copy per boot."""
    import atexit, tempfile
    f = tempfile.NamedTemporaryFile(prefix="os-disk-", suffix=".img", delete=False)
    f.write(bytes((i * 7 + 3) & 0xFF for i in range(512)))
    f.truncate(16 * 1024 * 1024)
    f.close()
    atexit.register(lambda: os.path.exists(f.name) and os.unlink(f.name))
    LAST_DISK[0] = f.name
    return f.name


def second_disk():
    """A 6 MiB raw image with its own sector-0 pattern (byte i = (i * 11 + 5) mod 256): the device manager
    must tell it apart from the first disk (slice DM). A fresh copy per boot."""
    import atexit, tempfile
    f = tempfile.NamedTemporaryFile(prefix="os-disk2-", suffix=".img", delete=False)
    f.write(bytes((i * 11 + 5) & 0xFF for i in range(512)))
    f.truncate(6 * 1024 * 1024)
    f.close()
    atexit.register(lambda: os.path.exists(f.name) and os.unlink(f.name))
    LAST_DISK2[0] = f.name
    return f.name


def _temp_image(prefix, data, size):
    import atexit, tempfile
    f = tempfile.NamedTemporaryFile(prefix=prefix, suffix=".img", delete=False)
    f.write(data)
    f.truncate(size)
    f.close()
    atexit.register(lambda: os.path.exists(f.name) and os.unlink(f.name))
    return f.name


def read_only_disk():
    """The read-only fault disk (PCI_FAULT_DISKS): 1 MiB, byte i of sector s = (s * 13 + i * 3 + 1) mod 256 (`ro_pattern` in the
    suite), so a driver that reads zeroes or the wrong sector is visible."""
    return _temp_image("os-disk-ro-", bytes((s * 13 + i * 3 + 1) & 0xFF for s in range(2048) for i in range(512)), 1024 * 1024)


def slow_disk():
    """The throttled fault disk (PCI_FAULT_DISKS): 16 MiB of zeros."""
    return _temp_image("os-disk-slow-", b"", 16 * 1024 * 1024)


def blkdebug_rules():
    """QEMU `blkdebug` rules for the read-only disk: every read that covers sector RO_BAD_SECTOR fails with EIO (an I/O error the
    device reports, `VIRTIO_BLK_S_IOERR`)."""
    import atexit, tempfile
    f = tempfile.NamedTemporaryFile("w", prefix="os-blkdebug-", suffix=".conf", delete=False)
    f.write(f'[inject-error]\nevent = "read_aio"\nerrno = "5"\nsector = "{RO_BAD_SECTOR}"\n')
    f.close()
    atexit.register(lambda: os.path.exists(f.name) and os.unlink(f.name))
    return f.name


def fsck_second_disk():
    """The second disk, looked at from the host once the guest is gone: the suite put a doofs volume on it (the disk
    filesystem server and the volume manager tests), and the host `fsck-doofs` must accept what is left, however the guest
    processes ended (FS-SPEC section 11, check 7)."""
    import subprocess
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    tool = os.path.join(here, "target", "debug", "fsck-doofs")
    if subprocess.run(["cargo", "build", "-q", "-p", "doofs-tools"], cwd=here).returncode != 0:
        return ["could not build the host fsck (cargo build -p doofs-tools)"]
    r = subprocess.run([tool, LAST_DISK2[0]], capture_output=True, text=True)
    if r.returncode != 0:
        return [f"fsck-doofs rejects the second disk (exit {r.returncode}):\n{r.stdout}{r.stderr}"]
    return []


# The tests whose failure decides a negative control (`--neg`): once one of them reports FAIL the verdict is in, and the rest of the
# boot is not run (the control of AB8 failed at about a tenth of its debug boot and then ran the other 250 tests for nothing, which
# put `kernel (abi)` over its 7-minute budget, red smoke 46165735874). A control whose guarded test passes runs to the end as before.
STOP_ON_FAIL = set()
STOPPED = []


def stop_at_verdict(proc, raw):
    """Kill QEMU when `raw` is the FAIL line of a test in STOP_ON_FAIL (the negative control has its answer)."""
    if not STOP_ON_FAIL or STOPPED:
        return
    m = TEST.match(raw.decode("utf-8", errors="replace").rstrip("\r\n"))
    if m and m[2] == "FAIL" and m[1] in STOP_ON_FAIL:
        STOPPED.append(m[1])
        proc.kill()


def run_profiled(cmd, kernel):
    """Like the plain run, but stamps every output line with the host time it arrived, and appends one
    row per test to $OS_PROFILE (TSV: label, test, host seconds the test took, guest ticks it took).
    The host time of a test is the gap between its `##TEST` line and the previous one (the first test
    is measured from the boot line). Slice TS step 0: used by `scripts/profile_tests.py`."""
    import threading
    import time
    label = os.environ.get("OS_PROFILE_LABEL") or (
        f"{kernel.split('/')[1] if kernel.startswith('target/') else kernel}"
        f"|smp{os.environ.get('OS_SMP', '1')}|{os.environ.get('OS_MACHINE', DEFAULT_MACHINE)}"
        f"|{os.environ.get('OS_CPU', 'rva23s64')}")
    start = time.monotonic()
    proc = host_cores.spawn(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE)
    stamped = []
    stall = host_stall.from_env(proc, lambda raw: stamped.append((time.monotonic(), raw)))
    client = []
    tcp_client = []
    http_client = []

    def pump():
        for raw in proc.stdout:
            stamped.append((time.monotonic(), raw))
            stop_at_verdict(proc, raw)
            if b"s9: httpd idle checked" in raw and not http_client:
                tp = forwarded_port("tcp", 7778)
                th = threading.Thread(target=host_httpd_client, args=(tp, live_emit), daemon=True)
                http_client.append(th)
                th.start()
            if b"s8: udpecho ready" in raw and not client:
                port = forwarded_port("udp", 7777)
                th = threading.Thread(target=host_udp_client, args=(port, HOST_NET.append), daemon=True)
                client.append(th)
                th.start()
            if b"s9: tcpecho ready" in raw and not tcp_client:
                tp = forwarded_port("tcp", 7778)
                th = threading.Thread(target=host_tcp_client, args=(tp, HOST_NET.append), daemon=True)
                tcp_client.append(th)
                th.start()

    t = threading.Thread(target=pump, daemon=True)
    t.start()
    try:
        status = proc.wait(timeout=TIMEOUT)
        timed_out = False
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        status, timed_out = None, True
    finally:
        if stall:
            stall.stop()
            print(stall.summary(), file=sys.stderr)
    t.join(timeout=5)
    for c in client + tcp_client + http_client:
        c.join(timeout=60)
    total = time.monotonic() - start
    out = b"".join(raw for _, raw in stamped)
    prev, ticks, rows = start, {}, []
    for when, raw in stamped:
        line = raw.decode("utf-8", errors="replace").strip()
        if line.startswith("tt: "):
            _, name, n = line.split()
            ticks[name] = n
        elif m := TEST.match(line):
            rows.append((m[1], when - prev))
            prev = when
    with open(os.environ["OS_PROFILE"], "a") as f:
        f.write(f"#boot\t{label}\t{total:.1f}\n")
        for name, secs in rows:
            f.write(f"{label}\t{name}\t{secs:.2f}\t{ticks.get(name, '')}\n")
    return out, status, timed_out


HOST_NET = []  # lines the host-side network client produced during the last run

def host_tcp_client(tcp_port, emit):
    """S9 step 4c: the host's own TCP as an independent client of the guest's echo listener, through `hostfwd=tcp`. 200,000
    bytes go out while the echo comes back on another thread; the host shuts down its write side; the echo must be complete,
    byte for byte, and end with a clean end-of-file (not a reset)."""
    import socket, threading, time
    want = tcp_pattern(11, 200_000)
    got = bytearray()
    bad = []
    s = None
    for _ in range(50):
        try:
            s = socket.create_connection(("127.0.0.1", tcp_port), timeout=10)
            break
        except OSError:
            time.sleep(0.2)
    if s is None:
        emit("##HOSTNET tcp_echo FAIL cannot connect to the forwarded port")
        return

    def reader():
        s.settimeout(30)
        try:
            while True:
                d = s.recv(65536)
                if not d:
                    return
                got.extend(d)
        except OSError as e:
            bad.append("read: %s" % e)

    th = threading.Thread(target=reader, daemon=True)
    th.start()
    try:
        for i in range(0, len(want), 8192):
            s.sendall(want[i:i + 8192])
        s.shutdown(socket.SHUT_WR)
    except OSError as e:
        bad.append("write: %s" % e)
    th.join(timeout=40)
    s.close()
    if bytes(got) != want:
        bad.append("echoed %d of %d bytes%s" % (len(got), len(want), "" if bytes(got) == want[:len(got)] else " (and wrong)"))
    emit("##HOSTNET tcp_echo " + ("FAIL " + "; ".join(bad) if bad else "PASS"))


def live_emit(line):
    """A host-client verdict, kept for the end of the run and printed at once (a run that ends early would otherwise lose it)."""
    HOST_NET.append(line)
    print(line.replace("##HOSTNET", "host net (live):", 1), flush=True)


def host_httpd_client(tcp_port, emit):
    """S9 step 7b, NLIM3: the host's own HTTP client against the guest's `httpd` through hostfwd=tcp: 45 connections (a download whose
    digest is checked, the index, 404, a symbolic link in the web root, HEAD, 405, three kinds of 400, 414, 431, 505, a hang-up in mid-head, and 32 downloads
    at once, all with the right digest within the exchange time). Every answer is checked; the server must then quit on its own after
    the 45th. The client starts once the guest has checked that `httpd` is idle when it has nothing to do."""
    import hashlib, socket, threading, time
    want_sha = hashlib.sha256(tcp_pattern(13, 200_000)).hexdigest()
    bad = []

    def raw(data, hangup=False, timeout=20, note=None):
        note = note if note is not None else ["", 0]
        note[0] = "connecting"
        for _ in range(60):
            try:
                s = socket.create_connection(("127.0.0.1", tcp_port), timeout=timeout)
                break
            except OSError:
                time.sleep(0.25)
        else:
            return None, b""
        note[0] = "connected"
        try:
            s.sendall(data)
            note[0] = "sent"
            if hangup:
                s.close()
                return None, b""
            buf = b""
            while True:
                d = s.recv(65536)
                if not d:
                    break
                buf += d
                note[0], note[1] = "receiving", len(buf)
            note[0] = "done"
            return buf.split(b"\r\n", 1)[0], buf
        except OSError as e:
            bad.append("socket error: %s" % e)
            return None, b""
        finally:
            s.close()

    def status(line):
        try:
            return int(line.split()[1])
        except Exception:
            return -1

    last = [None, b""]

    def get(path, extra=b"", method=b"GET", version=b"HTTP/1.1", note=None):
        line, body = raw(method + b" " + path + b" " + version + b"\r\nHost: x\r\n" + extra + b"\r\n", note=note)
        last[:] = [line, body]
        return line, body

    def check(name, cond):
        # (what came back, so that a failure behind the lossy relay says whether the answer was wrong, cut short or missing)
        if not cond:
            bad.append("%s (got %r, %d bytes)" % (name, last[0], len(last[1])))

    print("host net (live): httpd client started on port %d" % tcp_port, flush=True)
    line, body = get(b"/file.bin")
    head, _, payload = body.partition(b"\r\n\r\n")
    check("GET /file.bin: 200 and the digest", status(line) == 200 and hashlib.sha256(payload).hexdigest() == want_sha
          and b"Content-Length: 200000" in head and b"Connection: close" in head)
    line, body = get(b"/")
    check("GET /: index.html", status(line) == 200 and body.endswith(b"<html>hello from the OS</html>") and b"text/html" in body)
    line, _ = get(b"/nosuch")
    check("404", status(line) == 404)
    # (DL8: a link in the web root, to a file that is there, is not served)
    line, _ = get(b"/link")
    check("404 for a symbolic link", status(line) == 404)
    line, body = get(b"/file.bin", method=b"HEAD")
    check("HEAD: head only", status(line) == 200 and body.endswith(b"\r\n\r\n") and b"Content-Length: 200000" in body)
    line, body = get(b"/", method=b"POST")
    check("405 with Allow", status(line) == 405 and b"Allow: GET, HEAD" in body)
    line, _ = get(b"/../etc/passwd")
    check("400 for ..", status(line) == 400)
    line, _ = get(b"/%2e%2e/x")
    check("400 for an encoded ..", status(line) == 400)
    line, _ = get(b"/", extra=b"Content-Length: 5\r\n")
    check("400 for a body", status(line) == 400)
    line, _ = get(b"/" + b"a" * 1100)
    check("414", status(line) == 414)
    line, _ = get(b"/", extra=b"".join(b"H%d: v\r\n" % i for i in range(40)))
    check("431", status(line) == 431)
    line, _ = get(b"/", version=b"HTTP/2.0")
    check("505", status(line) == 505)
    raw(b"GET / HT", hangup=True)
    print("host net (live): httpd client: the 13 sequential exchanges are done, starting 32 downloads; failures so far: %s" % bad, flush=True)
    results = []

    notes = [["", 0] for _ in range(32)]

    def dl(i):
        l, b = get(b"/file.bin", note=notes[i])
        results.append(status(l) == 200 and hashlib.sha256(b.partition(b"\r\n\r\n")[2]).hexdigest() == want_sha)

    ts = [threading.Thread(target=dl, args=(i,), daemon=True) for i in range(32)]
    # (they start one by one, and this is not to be removed: libslirp listens on a host-forwarded port with a backlog of ONE unless the
    # embedder sets `hostfwd_listen_backlog` (src/slirp.c: `slirp->hostfwd_listen_backlog = 1`, used by `listen()` in src/socket.c
    # `tcpx_listen`; QEMU does not set it), so a burst of 32 simultaneous connects overflows the host kernel's accept queue and some are
    # reset on the host before the guest sees a SYN (a pcap of the guest's link showed 4 of 32 never produced one, and 2 more were reset
    # after their request, with no overflow, drop or refusal in the guest's stack). Each is given time to be connected and accepted by
    # slirp before the next.)
    for i, t in enumerate(ts):
        t.start()
        give_up = time.time() + 5
        while notes[i][0] in ("", "connecting") and time.time() < give_up:
            time.sleep(0.002)
        time.sleep(0.03)
    # (one deadline for all of them, so that the verdict is printed while the guest's test is still waiting, with where each one stood)
    end = time.time() + 80
    for t in ts:
        t.join(timeout=max(0.1, end - time.time()))
    stuck = [(i, n[0], n[1]) for i, n in enumerate(notes) if n[0] != "done"]
    if stuck:
        bad.append("downloads not finished after 80 s: %s" % stuck)
    check("32 downloads at once", len(results) == 32 and all(results))
    emit("##HOSTNET httpd " + ("FAIL " + "; ".join(bad) if bad else "PASS"))


def host_udp_client(hostport, emit):
    """Q4 (NET-SPEC 12.2): the host's own UDP stack as the independent client of the guest's echo program, through the
    hostfwd. Datagrams of 1, 100, 512 and 1472 bytes come back byte for byte from the same address and port; 200 in a row all
    come back; datagrams of 1473 and 3000 bytes are fragmented by slirp and the stack drops the fragments (nothing is echoed,
    the guest stays responsive: the next small datagram is still answered)."""
    import random, socket, time
    rng = random.Random(7)
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(3)
    dst = ("127.0.0.1", hostport)
    bad = []

    def exchange(data, wait=3.0):
        s.settimeout(wait)
        s.sendto(data, dst)
        try:
            got, who = s.recvfrom(4096)
        except socket.timeout:
            return None, None
        return got, who

    for n in (1, 100, 512, 1472):
        data = bytes(rng.randrange(256) for _ in range(n))
        got, who = exchange(data)
        if got != data:
            bad.append(f"{n}-byte datagram not echoed intact (got {None if got is None else len(got)})")
        elif who != dst:
            bad.append(f"{n}-byte echo came from {who}, not {dst}")
    ok200 = 0
    for i in range(200):
        data = bytes(rng.randrange(256) for _ in range(40)) + i.to_bytes(2, "big")
        got, _ = exchange(data)
        ok200 += got == data
    if ok200 != 200:
        bad.append(f"only {ok200} of 200 datagrams in a row were echoed")
    for n in (1473, 3000):
        got, _ = exchange(bytes(rng.randrange(256) for _ in range(n)), wait=1.0)
        if got is not None:
            bad.append(f"a {n}-byte datagram (fragmented by slirp) was echoed: the stack must drop fragments")
    # Q8: flood a guest endpoint whose owner stops reading; it must report datagrams dropped, answer pings meanwhile (the guest
    # checks that) and say when it has drained
    s.sendto(b"##stall", dst)
    time.sleep(0.4)
    for i in range(3000):
        s.sendto(b"F" * 64 + i.to_bytes(2, "big"), dst)
    time.sleep(3.0)  # (the guest drains its queue meanwhile, so the tail is delivered, not dropped)
    s.sendto(b"##tail", dst)  # the next delivered datagram carries the count of those dropped
    s.settimeout(15)
    try:
        while True:
            got, _ = s.recvfrom(4096)
            if got == b"##drained":
                break
    except socket.timeout:
        bad.append("the flooded guest never said it had drained")
    s.settimeout(3)
    got, _ = exchange(b"still alive")
    if got != b"still alive":
        bad.append("the guest stopped answering after the fragments")
    got, _ = exchange(b"##stop")  # tells the guest's echo loop to finish
    emit("##HOSTNET udp_echo " + ("FAIL " + "; ".join(bad) if bad else "PASS"))


# (T284) An address in the pause detector's `late-irq` record: the kernel prints link addresses as `kernel:0x<addr>`.
LATE_PC = re.compile(rb"kernel:(0x[0-9a-f]+)")


def demangle(name):
    """A mangled Rust name as a path of its identifiers, near enough to find the function (anything else as it is)."""
    if not name.startswith(("_ZN", "_R")):
        return name
    token = re.compile(r"Cs[0-9a-zA-Z]+_|B[0-9a-zA-Z]*_|s[0-9a-zA-Z]*_|(\d+)_?")
    parts, i = [], 2 if name.startswith("_R") else 3
    while i < len(name):
        m = token.match(name, i)
        if m and m.group(1):
            n = int(m.group(1))
            parts.append(name[m.end():m.end() + n])
            i = m.end() + n
        else:
            i = m.end() if m else i + 1
    if parts and re.fullmatch(r"h[0-9a-f]{16}", parts[-1]):
        parts.pop()
    return "::".join(p for p in parts if p) or name


def user_programs(path):
    """The programs of a `kernel.syms` file (`kernel/build.rs`): {(rt_start, app_main): sorted (address, size, name)}, a pair that two programs
    have being no program's; and under its name each module of a dynamic program (DL1)."""
    found, twice, table = {}, set(), None
    try:
        with open(path, errors="replace") as f:
            for line in f:
                words = line.rstrip("\n").split(" ", 2 if not line.startswith(("=", "@")) else 3)
                if words[0] in ("=", "@"):
                    key = (int(words[2], 16), int(words[3], 16)) if words[0] == "=" else words[1]
                    if key in found:
                        twice.add(key)
                    table = found[key] = []
                else:
                    table.append((int(words[0], 16), int(words[1], 16), words[2]))
    except (OSError, ValueError, IndexError, AttributeError):
        return {}
    return {k: sorted(t) for k, t in found.items() if k not in twice}


def function_at(table, addr):
    """The name of the function of `table` that `addr` is in (None: none)."""
    i = bisect.bisect_right(table, (addr, float("inf"), "")) - 1
    if i < 0 or addr >= table[i][0] + max(table[i][1], 1):
        return None
    return demangle(table[i][2])


def name_trace(raw, kernel):
    """A user program's `##TRACE` line (`rt`'s panic handler) with each return address followed by `<function>`. The program is the one of the
    booted kernel's `kernel.syms` that has `rt_start` and `app_main` where the line says."""
    m = re.search(rb"##TRACE rt_start=(0x[0-9a-f]+) app_main=(0x[0-9a-f]+)((?: (?:[^ +]+\+)?0x[0-9a-f]+)*)", raw)
    if not m:
        return raw
    tables = user_programs(kernel + ".syms")
    table = tables.get((int(m.group(1), 16), int(m.group(2), 16)))
    if table is None:
        return raw
    words = []
    for word in m.group(3).split():
        # (a return address is after its call: the byte before it is in the caller, though the call may end the function. `module+0x...`: a
        # module of a dynamic program, DL1)
        module, plus, at = word.rpartition(b"+")
        of = tables.get(module.decode(errors="replace"), []) if plus else table
        name = function_at(of, int(at, 16) - 1)
        words.append(word + (f" <{name}>".encode() if name else b""))
    return raw[:m.start(3)] + b" " + b" ".join(words) + raw[m.end(3):]


# The suite test whose program panics on purpose, and what its `##TRACE` line must name, in order.
TRACE_TEST = "a_panic_prints_a_backtrace"
TRACE_CHAIN = re.compile(r"^user: ##TRACE .*<hello::trace_three>.*<hello::trace_two>.*<hello::trace_one>.*<main>")


# DL1: the dynamic program that panics on purpose, from a function a library of its calls: the walk names each module's function, and the loader's
# own lines for the loads that fail on purpose.
DYN_TRACE_TEST = "a_dynamic_programs_trace_names_its_modules"
DYN_TRACE_CHAIN = re.compile(
    r"^user: ##TRACE .*dyntest\+0x[0-9a-f]+ <trace_leaf> libdyna\.so\+0x[0-9a-f]+ <a_call> dyntest\+0x[0-9a-f]+ <trace_mid> dyntest\+0x[0-9a-f]+ <main>")
# DL8: the dynamic daemon that panics on purpose (`FAULT=panic`), whose end is `libos.so`'s (`LIBOS_SYSTEM`): the walk names the daemon's own frames as its module
SYS_TRACE_TEST = "a_daemon_linked_dynamically_serves_and_refuses_for_memory"
SYS_TRACE_CHAIN = re.compile(r"^user: ##TRACE .* clockd\+0x[0-9a-f]+ <app_main>")
LOAD_LINES = {
    "a_missing_library_ends_the_load_with_its_name": re.compile(r"^user: ##LOAD libgone\.so: not found$"),
    "a_missing_symbol_version_ends_the_load_with_its_name": re.compile(r"^user: ##LOAD dynversion: no symbol a_extra@VERS_2$"),
    "a_load_refused_for_memory_ends_with_its_line": re.compile(r"^user: ##LOAD \S+: no memory$"),
}


def trace_problems(lines, tests):
    """The programs that panic on purpose (`TRACE_TEST`, `DYN_TRACE_TEST`): the walk in each `##TRACE` line names the calls down to the panic. And
    the `##LOAD` line of each load that fails on purpose (DL1)."""
    ran = {n for n, _, _ in tests}
    bad = [f"{test}: no ##LOAD line {want.pattern!r}" for test, want in LOAD_LINES.items() if test in ran and not any(want.match(l) for l in lines)]
    for test, chain, want in ((TRACE_TEST, TRACE_CHAIN, "trace_three, trace_two, trace_one and main"),
                              (DYN_TRACE_TEST, DYN_TRACE_CHAIN, "trace_leaf, a_call, trace_mid and main, each in its module"),
                              (SYS_TRACE_TEST, SYS_TRACE_CHAIN, "clockd's app_main in its module")):
        if test in ran and not any(chain.match(l) for l in lines):
            bad.append(f"{test}: no ##TRACE line names {want}: {[l for l in lines if '##TRACE ' in l]}")
    return bad


def symbolizer(kernel):
    """A function that adds `<name+offset>` after each `kernel:0x` address of a serial line, from the ELF's symbol table."""
    table = []
    loading = threading.Lock()

    def load():
        with loading:
            if not table:
                rows = []
                read(rows)
                table.extend(sorted(rows))

    def read(table):
        with open(kernel, "rb") as f:
            data = f.read()
        shoff = struct.unpack_from("<Q", data, 0x28)[0]
        shentsize, shnum = struct.unpack_from("<HH", data, 0x3A)
        secs = [struct.unpack_from("<IIQQQQIIQQ", data, shoff + i * shentsize) for i in range(shnum)]
        for _, typ, _, _, off, size, link, _, _, entsize in secs:
            if typ != 2:  # (SHT_SYMTAB)
                continue
            stroff = secs[link][4]
            for j in range(size // entsize):
                st_name, st_info, _, _, value, st_size = struct.unpack_from("<IBBHQQ", data, off + j * entsize)
                if st_info & 0xF == 2:  # (STT_FUNC)
                    end = data.index(b"\0", stroff + st_name)
                    table.append((value, st_size, data[stroff + st_name:end].decode("latin-1")))

    def name(m):
        addr = int(m.group(1), 16)
        i = bisect.bisect_right(table, (addr, float("inf"), "")) - 1
        if i < 0 or addr >= table[i][0] + max(table[i][1], 1):
            return m.group(0)
        return m.group(0) + f" <{demangle(table[i][2])}+{addr - table[i][0]:#x}>".encode()

    def annotate(raw):
        if b"##TRACE " in raw:
            return name_trace(raw, kernel)
        if b"late-irq" not in raw:
            return raw
        try:
            if not table:
                load()
        except (OSError, ValueError, struct.error, IndexError):
            return raw  # (the line without names is still the record)
        return LATE_PC.sub(name, raw)

    def of(addr):
        """` <name+offset>` for a linked address (empty: no function there, or the ELF cannot be read)."""
        try:
            if not table:
                load()
        except (OSError, ValueError, struct.error, IndexError):
            return ""
        i = bisect.bisect_right(table, (addr, float("inf"), "")) - 1
        if i < 0 or addr >= table[i][0] + max(table[i][1], 1):
            return ""
        return f" <{demangle(table[i][2])}+{addr - table[i][0]:#x}>"

    annotate.of = of
    return annotate


KASLR_SLID = re.compile(rb"kaslr: image slid (0x[0-9a-f]+) bytes")
# [the lookup of the booted kernel's symbols, the slide its boot reported (None: none, as the release kernel, which slides and says nothing)]
KERNEL_NAMES = [None, None]


def kernel_names(line):
    """A monitor line (`pc`, or the registers' first: `x0/zero ... x1/ra ...`), with the function on a line after it for an address in the kernel's image: a hart that spins in the
    kernel is named by nothing else (it is not idle, so the kernel's own stall report may never come)."""
    of, slide = KERNEL_NAMES
    m = re.search(r"(?:^pc|x1/ra)\s+([0-9a-f]{16})", line)
    if of is None or slide is None or not m or int(m.group(1), 16) < 0xFFFFFFFF80000000:
        return line
    name = of(int(m.group(1), 16) - slide)
    return line + ("\n   " + name if name else "")


def run_streaming(cmd):
    """Run QEMU, collect its output, and (when the guest announces its UDP echo program) run the host client against it."""
    import threading
    import time
    proc = host_cores.spawn(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    chunks = []

    def say_when():
        # (QEMU's own messages are not in the serial log: each is passed on with the last test done, or nothing says which test a device error came from)
        for raw in proc.stderr:
            done = next((c for c in reversed(chunks) if c.startswith(b"##TEST ")), None)
            last = done[7:].split()[0].decode(errors="replace") if done else "(none yet)"
            print(f"{raw.decode(errors='replace').rstrip()}  [after ##TEST {last}]", file=sys.stderr, flush=True)

    errs = threading.Thread(target=say_when, daemon=True)
    errs.start()
    # (T284: the injector's `##HOSTSTALL` lines go into the log between the guest's whole lines)
    stall = host_stall.from_env(proc, chunks.append)
    last_out = [time.monotonic()]
    annotate = symbolizer(cmd[cmd.index("-kernel") + 1]) if "-kernel" in cmd else lambda raw: raw
    KERNEL_NAMES[0], KERNEL_NAMES[1] = getattr(annotate, "of", None), None
    client = []
    tcp_client = []
    http_client = []

    def pump():
        for raw in proc.stdout:
            raw = annotate(raw)
            slid = KASLR_SLID.search(raw)
            if slid:
                KERNEL_NAMES[1] = int(slid.group(1), 16)
            chunks.append(raw)
            # (the guest's own report of a stall is no progress: it must not push back the harness's look and kill. Its hart lines begin with a space)
            if not raw.lstrip().startswith((b"stalldiag:", b"leak:")):
                last_out[0] = time.monotonic()
            stop_at_verdict(proc, raw)
            if b"s9: httpd idle checked" in raw and not http_client:
                tp = forwarded_port("tcp", 7778)
                t = threading.Thread(target=host_httpd_client, args=(tp, live_emit), daemon=True)
                http_client.append(t)
                t.start()
            if b"s8: udpecho ready" in raw and not client:
                port = forwarded_port("udp", 7777)
                t = threading.Thread(target=host_udp_client, args=(port, HOST_NET.append), daemon=True)
                client.append(t)
                t.start()
            if b"s9: tcpecho ready" in raw and not tcp_client:
                tp = forwarded_port("tcp", 7778)
                t = threading.Thread(target=host_tcp_client, args=(tp, HOST_NET.append), daemon=True)
                tcp_client.append(t)
                t.start()

    t = threading.Thread(target=pump, daemon=True)
    t.start()
    started = time.monotonic()
    status, timed_out = None, False
    try:
        status, timed_out = wait_streaming(proc, started, last_out, chunks)
    finally:
        if stall:
            stall.stop()
            print(stall.summary(), file=sys.stderr)
    t.join(timeout=5)
    errs.join(timeout=5)
    for c in client + tcp_client + http_client:
        c.join(timeout=60)
    return b"".join(chunks), status, timed_out


BEAT = 30  # seconds between the progress lines of a boot


def wait_streaming(proc, started, last_out, chunks):
    """Wait for QEMU to exit, or kill it on the run's ceiling or a stall of its output: (status, timed out)."""
    import time
    status, timed_out = None, False
    next_beat = started + BEAT
    peeked = None  # (the `last_out` time a silence was looked at for: one look per silence)
    while True:
        try:
            status = proc.wait(timeout=1)
            break
        except subprocess.TimeoutExpired:
            now = time.monotonic()
            if now >= next_beat:
                # Progress for a log read while the job still runs, or after it was cancelled (red smoke 47617627701: `kernel (ktest 4 harts)` hit its job limit with
                # no output at all, so nothing said which test it was in): the host time, the tests done and the last one.
                done = [c for c in list(chunks) if c.startswith(b"##TEST ")]
                last = done[-1][7:].split(b" ")[0].decode(errors="replace") if done else "(none yet)"
                print(f"## boot progress: {now - started:.0f} s on the host, {len(done)} tests done, last: {last}", file=sys.stderr, flush=True)
                next_beat = now + BEAT
            if now - last_out[0] > PEEK and peeked != last_out[0] and now - started <= TIMEOUT:
                # A silence that is not yet a stall (STALL is longer than a job's last minutes: the streams epic's smoke a hung with no output from 195 s of its boot, and the 10-minute
                # job was cut at 375 s, five seconds before STALL would have looked): the harts are looked at once now, and the boot goes on (red epic gate 51752444718).
                peeked = last_out[0]
                done = [c for c in list(chunks) if c.startswith(b"##TEST ")]
                last = done[-1][7:].split(b" ")[0].decode(errors="replace") if done else "(none yet)"
                print(f"## no output for {now - last_out[0]:.0f} s (the last test done: {last}); the harts, once:{stall_diagnosis()}", file=sys.stderr, flush=True)
                continue
            if now - started > TIMEOUT:
                TIMEOUT_REASON[0] = f"timed out after {TIMEOUT} s" + stall_diagnosis()
            elif now - last_out[0] > STALL:
                guest = [c for c in chunks if not c.lstrip().startswith((b"##HOSTSTALL ", b"stalldiag:", b"leak:"))]  # (the guest's last line, not the injector's)
                TIMEOUT_REASON[0] = f"stalled: no output for {STALL} s (the last line: {b''.join(guest[-1:]).decode(errors='replace').strip()[:100]!r})" + stall_diagnosis()
            else:
                continue
            proc.kill()
            proc.wait()
            status, timed_out = None, True
            break
    return status, timed_out


# The smoke tier runs the suite as three boots that CI starts as parallel jobs (OS_SHARD=a | b | c; TESTING.md, OD121, Budgets): the guest
# runs only its part when the kernel line says `shard=a` or `shard=b`. Shard b is the network tests (`net_*` and the C sockets test), the three heaviest stress tests, the two swap tests and `LIFECYCLE_HEAVY`
# (the same rule is in init/src/bin/suite.rs). Without OS_SHARD the whole suite runs, as the soak tier does.
SHARD = os.environ.get("OS_SHARD", "")
if SHARD not in ("", "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "x"):
    sys.exit(f"OS_SHARD must be a, b, c, d, e, f, g, h, i, j, k, l, m or x, not {SHARD!r}")
# The exhaustion boot (T255, `make os-ktest-exhaust`; not in smoke or soak: the owner decides where it runs): the kernel's own tests and one test of
# the suite, `EXHAUST_TEST`, which fills the machine's commit, on a small machine, with no network and no disks (it needs neither, and the checks of
# the System tests that use them do not apply).
EXHAUST_TEST = "user_memory_is_refused_before_the_kernel_runs_dry"
# The 4 GiB kernel-only boot (`make os-ktest-big`, `os-ktest-big-threads`) runs as two boots, so that neither outgrows its 300 s (TESTING.md, Budgets): `OS_KPART=rest` runs
# every Kernel test but `BIG_SECOND_HALF`, `OS_KPART=threads` runs those alone (after the kernel's own): `BIG_THREADS_TEST` (the one that makes 33,000 threads: 98 s of
# guest time) and, since the ipc-fast epic, five more of the slowest (45 to 75 s of guest time; TESTING.md, Budgets). The same list is in `init/src/bin/suite.rs`.
KPART = os.environ.get("OS_KPART", "")
BIG_THREADS_TEST = "more_threads_than_the_old_stack_window_held"
BIG_SECOND_HALF = [
    BIG_THREADS_TEST, "the_process_backstop_is_exact_with_stock_on_other_harts", "cost_does_not_grow_with_the_number_of_objects",
    "many_processes_and_the_calls_that_once_locked_every_space", "channel_call_takes_two_sections",
    "fenced_writers_wake_at_the_walks_end_on_four_harts"]
# The four-hart debug boot (`make os-ktest-4`, `os-ktest-4-swap`) is two boots for the same reason: `OS_KPART=noswap` runs every Kernel test but `SWAP_HEAVY` (the three heavy
# swap tests, 134 s of guest time, and OMM4's `passes_take_no_global_lock`, which attaches a swap area too), `OS_KPART=swap` runs those (and `LIFECYCLE_HEAVY`) alone after the kernel's own.
SWAP_PREREQ = "fetch_the_program_image"  # (the swap tests, and some of `BIG_SECOND_HALF`, launch children from the image it fetches)
SWAP_HEAVY = ["committed_memory_beyond_ram_survives_on_swap", "swapd_death_fails_only_the_pages_on_swap", "a_fork_child_on_swap_sees_its_snapshot",
              "passes_take_no_global_lock", "a_swapped_out_strings_vmo_is_taken",
              # (AVR6: the swap reads' waits, each with swap areas of its own)
              "a_swap_read_waits_for_its_window_page", "a_swap_read_waits_for_a_frame_a_write_frees", "a_swap_read_with_no_frame_and_nothing_in_flight_is_no_memory", "a_flush_that_is_no_threads_ends_a_starved_read_with_nothing_in_flight_no_memory", "a_starved_entry_marks_before_it_counts", "a_room_wait_ends_by_a_write_answer_or_no_memory", "a_decommit_ends_the_wait_for_a_swapped_page",
              # (T389: `pager_supply` from a source out on swap)
              "a_supply_from_a_swapped_source_waits_for_the_swap_read", "a_supply_from_a_swapped_source_fails_with_the_swap_reads_failure", "a_supply_from_a_swapped_source_ends_with_the_swap_areas_death", "a_supply_from_a_swapped_source_ends_when_the_supplier_is_interrupted", "a_supply_does_not_read_a_swapped_source_page_the_destination_has",
              # (AVR2: the read requests' two swap tests)
              "a_swapped_page_needs_no_flag", "a_read_request_reads_swapped_pages_with_no_thread_waiting", "a_read_request_with_no_frame_and_nothing_in_flight_ends_no_memory"]
# The five heavy lifecycle tests (80 to 95 s of guest time on a slow runner; TESTING.md, Budgets): they run in the swap half of the four-hart boot, not the noswap half,
# and in smoke shard `b`, not `a`, so that neither of the jobs that ran them meets its 10 minutes. The same list is in `init/src/bin/suite.rs`.
LIFECYCLE_HEAVY = [
    "lifecycle_calls_take_no_global_lock", "a_thread_runs_only_after_its_record_is_complete",
    "process_calls_take_no_global_lock", "a_spawn_racing_the_last_thread_exit_is_refused_or_counted",
    "a_thread_made_suspended_and_resumed_at_once_is_never_left_parked"]
# Tests that run in the swap half of the four-hart boot and in no other boot: the IOL3 test that makes 1030 files (90 to 115 s of guest time on the CI runner: every job that ran
# it with the rest went over its 10 minutes), and the seven AVR6 swap tests whose rig needs a machine as a boot with nothing before it leaves it (T382: in a full boot the fill swaps
# out 750 to 4,250 pages fewer than the slots, however often the rig is rebuilt; the cascade of failing tests ran four jobs out of their 10 minutes). The same list is in `init/src/bin/suite.rs`.
SLOW_DISK_TEST = "a_full_volume_of_promises_does_not_refuse_a_rename_an_unlink_or_an_attribute"
SWAP_HALF_ONLY = [
    "fsd_maps_more_than_1024_files",
    "a_swap_read_waits_for_a_frame_a_write_frees",
    "a_swap_read_with_no_frame_and_nothing_in_flight_is_no_memory",
    "a_flush_that_is_no_threads_ends_a_starved_read_with_nothing_in_flight_no_memory",
    "a_starved_entry_marks_before_it_counts",
    "a_room_wait_ends_by_a_write_answer_or_no_memory",
    "a_decommit_ends_the_wait_for_a_swapped_page",
    "a_read_request_with_no_frame_and_nothing_in_flight_ends_no_memory",
    # (STR10's follow-up: 400 files and a volume filled by stream writers, a rename, an attribute and a cut after each: 32 s of guest time on a developer's machine, about 65 on the runner,
    # in every kernel-only boot; moved here on 2026-12-25, the streams epic's gate, where `kernel (ktest release, part 2)` was cancelled at its 10 minutes in it)
    SLOW_DISK_TEST]
if KPART not in ("", "rest", "threads", "noswap", "swap"):
    sys.exit(f"OS_KPART must be rest, threads, noswap or swap, not {KPART!r}")
if KPART and os.environ.get("OS_SHARD") != "k":
    sys.exit("OS_KPART needs OS_SHARD=k")

# A slice of a kernel-only boot (`OS_KSLICE=<i>/<n>`, with OS_SHARD=k): the Kernel tests whose name hashes (32-bit FNV-1a, the suite's `slice_hash`) to `i` of `n`, and the
# tests that fetch images the others use (`fetch_...`). The slices of one boot together are the boot (TESTING.md, Budgets: the jobs of the optimised and the shuffled kernel, the one-hart
# boot and the four-hart debug boot were split this way). Tests are told apart by name only, so a test added later lands in one slice and the slices stay about as long as each other.
SLICE = None
if os.environ.get("OS_KSLICE"):
    try:
        _i, _n = (int(x) for x in os.environ["OS_KSLICE"].split("/"))
    except ValueError:
        sys.exit(f"OS_KSLICE must be <i>/<n>, not {os.environ['OS_KSLICE']!r}")
    if not (2 <= _n <= 255 and 0 <= _i < _n):
        sys.exit(f"OS_KSLICE needs 2 <= n <= 255 and 0 <= i < n: {os.environ['OS_KSLICE']!r}")
    if os.environ.get("OS_SHARD") != "k":
        sys.exit("OS_KSLICE needs OS_SHARD=k")
    SLICE = (_i, _n)


def slice_hash(name):
    """The suite's `slice_hash`: 32-bit FNV-1a of the name."""
    h = 2166136261
    for b in name.encode():
        h = ((h ^ b) * 16777619) & 0xFFFFFFFF
    return h


def ran_in_boot(name):
    """Whether this boot runs the test: in its slice, and not skipped as `slow` by a kfast boot."""
    return in_slice(name) and not (SHARD == "k" and KFAST and name in SLOW_TESTS)
def in_slice(name):
    """Whether this boot's slice runs the test (every test, with no slice)."""
    return SLICE is None or name.startswith("fetch_") or slice_hash(name) % SLICE[1] == SLICE[0]
if SHARD == "x":
    os.environ["OS_NET"] = "0"
    os.environ["OS_DISK"] = "0"
    os.environ.setdefault("OS_RAM", "128M")
# The end-of-range counter boot (T261 A5, OD158 (2), `make os-ktest-counters-end`, a soak target): the counters start near their ends (`ff=`), the
# kernel runs none of its scheduler and SMP tests (they make kernel threads the ids have no room for), the suite runs `END_OF_RANGE_TESTS` (the
# image fetch and the test that uses the counters up), the kernel its leak checks and then `counters_stop_at_the_end`. No network and no disks.
END_OF_RANGE_TESTS = ["fetch_the_program_image", "counters_refuse_at_their_end"]
END_OF_RANGE_REQUIRED = END_OF_RANGE_TESTS + [
    "init_runs_in_user_mode_and_passes", "process_teardown_returns_every_frame", "no_process_or_vmo_survives_init",
    "no_kernel_thread_survives_init", "kernel_stack_budget", "process_exit_releases_all_objects", "counters_stop_at_the_end"]
if SHARD == "e":
    os.environ["OS_NET"] = "0"
    os.environ["OS_DISK"] = "0"
if SHARD == "k":
    # the kernel-only boot (KT1, KERNEL-V1-SPEC 8): the Kernel tests of `init/ktests.txt` and the kernel's own, no network. The PCI
    # disks stay (IOMMU10: the block rig's tests are Kernel tests, at one, two and four harts); OS_DISK=0 still removes them.
    os.environ["OS_NET"] = "0"
if os.environ.get("OS_NET") == "0" and SHARD in ("", "b", "l"):
    # IOMMU11: the network function is always on the bus (the suite's PCI tests list and claim it), so a boot without the network
    # has no way to make the network tests skip: they would run against a function with no backend and fail. Run shard a or k.
    sys.exit("OS_NET=0 needs OS_SHARD=a, c, d, f, g, h, i, j, k or m (the network tests run in shards b and l and the whole suite)")
if (any(o.strip() in ("sleep=off", "sleep=no", "sleep=false") for o in os.environ.get("OS_ICOUNT", "").split(","))
        and not (os.environ.get("OS_RECORD") or os.environ.get("OS_REPLAY"))  # (record and replay use their own -icount)
        and os.environ.get("OS_DISK") != "0" and os.environ.get("OS_PCI_TEST") != "0"):
    # Under `-icount sleep=off` the guest's clock jumps to its next timer deadline as soon as the guest idles (QEMU's
    # `icount_start_warp_timer`), so a disk request the host completes asynchronously (its block layer's thread pool: a flush is
    # an fsync) can take any amount of guest time: `blkd`'s two-second TIMEOUT and the suite's waits for a disk's interrupt expire
    # before the host has finished. Guest time bounds no host I/O there, so no test of a disk can pass or fail on its merits: such a
    # boot leaves the disks off (the instruction counts, `make os-count`; the disk path is the other Kernel boots' to prove).
    sys.exit("OS_ICOUNT with sleep=off needs OS_DISK=0: guest time does not bound the host's disk I/O in that mode")


def icount_sleep_off():
    """Whether OS_ICOUNT asks for `sleep=off`: the guest's clock is then its instruction count, which the host cannot pause."""
    return any(o.strip() in ("sleep=off", "sleep=no", "sleep=false") for o in os.environ.get("OS_ICOUNT", "").split(","))


def _read_lines(path):
    with open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", path)) as f:
        return [l.strip() for l in f if l.strip() and not l.startswith("#")]


# The Kernel tests of the suite (`init/ktests.txt`, which the guest reads too) and every test the suite defines.
KERNEL_TESTS = {l.split()[0] for l in _read_lines("init/ktests.txt")}
SLOW_TESTS = {l.split()[0] for l in _read_lines("init/ktests.txt") if len(l.split()) > 1 and l.split()[1] == "slow"}
KFAST = os.environ.get("OS_KFAST") == "1"
def _suite_tests():
    src = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "init", "src", "bin", "suite.rs")).read()
    body = src[src.index("let tests: &[Test] = &["):]
    body = body[:body.index("\n    ];")]
    return set(re.findall(r'\(\s*"([a-z0-9_]+)",\s*[a-z0-9_:]+\s*,?\s*\)', body))


SUITE_TESTS = _suite_tests()


def _fresh_machine():
    """`FRESH_MACHINE` of init/src/bin/suite.rs: the tests that need a fresh machine (2 MiB blocks), which the suite runs first (TESTING.md)."""
    src = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "init", "src", "bin", "suite.rs")).read()
    m = re.search(r"const FRESH_MACHINE: &\[&str\] = &\[(.*?)\];", src, re.S)
    return re.findall(r'"([a-z0-9_]+)"', m.group(1)) if m else []


FRESH_MACHINE = _fresh_machine()
# The tests that take the machine down or fill it with kernel-held frames for good: the object registry's fill to its backstop, and the swap tests (which are defined above).
# (`SLOW_DISK_TEST` is in `SWAP_HALF_ONLY` for its time alone: it takes no frames for good)
MACHINE_CONSUMERS = ["the_object_cap_is_reached_without_a_kernel_panic"] + SWAP_HEAVY + [n for n in SWAP_HALF_ONLY if n != SLOW_DISK_TEST]


def fresh_machine_problems(order):
    """A test that needs a fresh machine ran after one that takes the machine down (the names in the order the log has them)."""
    first_consumer = next((i for i, n in enumerate(order) if n in MACHINE_CONSUMERS), None)
    if first_consumer is None:
        return []
    late = [n for i, n in enumerate(order) if n in FRESH_MACHINE and i > first_consumer]
    return [f"tests that need a fresh machine ran after {order[first_consumer]}: {late}"] if late else []

# HD4 part 3 (`make os-ktest-release-content`): the kernel is built with the `release-suite` feature, which has the release content (no boot self-tests,
# no scheduler or SMP tests) and still runs the suite and `user_tests.rs`'s checks. So the kernel's own boot tests are not required of it: what stays is
# every test of the suite, what `user_tests.rs` reports, and the scheduler class line.
RELEASE_SUITE = os.environ.get("OS_RELEASE_SUITE") == "1"


def _user_tests_names():
    src = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "kernel", "src", "user_tests.rs")).read()
    return set(re.findall(r'"([a-z0-9_]+)"', src)) | {"scheduler_class_is_fixed_priority"}


RELEASE_SUITE_KEEP = SUITE_TESTS | _user_tests_names() if RELEASE_SUITE else set()


def is_system_test(name):
    """A test of the suite that a kernel-only boot must not run (it starts a server or needs a disk or the network)."""
    return name.startswith("lua_upstream_") or (name in SUITE_TESTS and name not in KERNEL_TESTS)


# (the stress tests and the five heavy lifecycle tests left shard b for c, d and f on 2026-12-27: the sockets epic's net tests made b dearer by 150 s on a developer's machine; `MOVED_FROM_B`
# names them, and the shard lists below hold them)
MOVED_FROM_B = {
    "c": ["process_calls_take_no_global_lock"],
    "f": ["a_thread_made_suspended_and_resumed_at_once_is_never_left_parked"],
    # (of the four that went to `c`, three went on to `h` on 2026-12-27: smoke c was cut at its 10 minutes)
    "h": ["ten_thousand_threads_leak_nothing", "a_thread_hog_cannot_exhaust_the_kernel", "lifecycle_calls_take_no_global_lock"],
    # (of the four that went to `d`, all went on to `i` on 2026-12-27, the second round: smoke d was cut at its 10 minutes)
    "i": ["cycles_do_not_grow_memory", "committed_memory_beyond_ram_survives_on_swap", "a_thread_runs_only_after_its_record_is_complete",
          "a_spawn_racing_the_last_thread_exit_is_refused_or_counted"]}


def is_shard_b_test(name):
    return is_net_test(name) and name not in SHARD_L_TESTS


# Shard c (red smoke 47630980214 on the wake-observers epic: smoke a was cancelled at its 10 minutes with 577 of 607 tests done): the slowest tests of what was shard a,
# 126 of its 265 s on a developer's machine (the same list is in `init/src/bin/suite.rs`; 13 of the 30 went to shard h on 2026-12-27, below). The last five are the kernel-limits epic's (its gate, runs 49751941313 and 49787943122: smoke a at 9 m 08 s,
# then cancelled at its 10 minutes): the five slowest of what was left, 59 s of the CI runner's 356 s. The tests carry `fetch_the_program_image` with them like shard b does.
SHARD_C_TESTS = [
    "map_fixed_replace_is_atomic", "volmgr_retries_a_busy_device_and_publishes_only_mounted_volumes", "cost_does_not_grow_with_the_number_of_objects",
    "queued_handles_are_charged_to_the_budget", "symlinks_are_followed_by_the_client_not_the_server", "basic_golden_corpus_on_the_target",
    "a_kill_storm_on_a_stream_loses_no_range", "two_thousand_threads_live", "benchmarks_run_and_report", "the_object_cap_is_reached_without_a_kernel_panic",
    "kernel_records_are_charged_for_what_they_hold", "a_c_program_waits_for_200_children_by_events", "a_shell_call_waits_past_30_seconds_for_its_reply",
    "a_shared_pi_lock_passed_among_three_processes_never_refuses", "two_writers_over_the_limit_and_the_volume_both_finish", "a_fork_with_100000_handles_works"] + MOVED_FROM_B["c"]
SHARD_C_PREREQ = "fetch_the_program_image"
# Shard d (the epic gate of run 50431842414: smoke a took 570 of its 600 seconds, 405 of them the boot): the next slowest tests of what was left of shard a, 135 of its 294 s of guest time
# (the same list is in `init/src/bin/suite.rs`). None of them is a test whose marker a boot of shard a looks for (the disks, the interrupt object, the transcripts), so the shard's checks are
# the plain ones, as shard c's. The tests carry `fetch_the_program_image` with them like shard c does.
SHARD_D_TESTS = [
    # (SGN's signal tests, moved from shard a on 2026-12-30: smoke a was cancelled at its 10 minutes on the signals gate, run 52770927033)
    "a_refused_fork_ends_the_child_the_process_server_holds", "a_thousand_signals_to_a_stopped_program_are_not_lost_as_a_set",
    "a_c_program_passes_linux_sized_arguments", "fenced_writers_wake_at_the_walks_end_on_four_harts", "channel_call_takes_two_sections",
    "diagnostics_take_no_global_lock", "a_c_program_polls_1000_pipes_at_a_constant_cost", "memory_calls_take_no_global_lock", "a_fork_bomb_stops_at_the_allowance",
    "jobs_do_not_leak", "a_call_lends_its_priority_to_the_server", "a_thread_spawned_during_a_process_channel_install_is_covered",
    "killing_a_job_of_200_processes_tears_them_all_down", "the_process_backstop_is_exact_with_stock_on_other_harts", "a_client_at_quota_stalls_only_itself",
    "record_locks_and_flock_between_processes_match_the_host", "a_full_disk_is_enospc_at_the_write_never_after_it", "a_mapped_store_on_a_full_disk_is_sigbus",
    "record_locks_through_fsd_match_the_host", "d"]
# (the second round, 2026-12-27: eight of these and the four of `MOVED_FROM_B["i"]` went to shard `i`, the swap tests and the heavier of the rest, 74 of the 151 s of a developer's machine)

# Shard f (the streams epic's gate, run 51744664572: smoke a was cancelled at its 10 minutes with 720 of about 950 tests done at 360 s of boot; the job's build takes 3.6 minutes, the boot of
# a would have taken about 450 s): 86 mid-sized tests (now about a third; the rest are shard m) of what was left of shard a, 91 of its 249 s on a developer's machine (the same list is in `init/src/bin/suite.rs`). Shards b, c and d had no room
# (7.1, 7.9 and 9.9 minutes in that run). None of them is a test whose marker a boot of shard a looks for (the disks, the interrupt object, the transcripts, the I/O faults, the lock census's classes),
# so the shard's checks are the plain ones, as shard c's and d's. The tests carry `fetch_the_program_image` with them.
SHARD_F_TESTS = [
    "open_posix_timer_and_clock_cases_pass",
    "open_posix_signal_cases_pass_second_half",  # (SGN12: half of the signal group; the other half is in shard m)
    "a_net_request_lends_its_priority_to_the_stack",
    "servers_a_test_leaves_do_not_use_up_the_cells", "two_shells_append_to_one_log",
    "a_thread_held_off_by_the_fence_lends_its_priority_to_the_walker", "a_file_mapped_by_another_job_can_be_truncated", "timer_slack_is_not_capped", "a_launched_program_inherits_its_parents_limits",
    "sleep_never_wakes_early", "many_processes_and_the_calls_that_once_locked_every_space", "memfsd_listing_pages_and_a_slow_client_stalls_only_itself", "devd_queues_random_reads_past_the_backend_and_skips_the_gone",
    "a_touch_past_the_end_of_a_file_is_one_fault_everywhere",
    "many_launcher_spawns_do_not_leak", "a_launcher_started_program_may_fork_and_its_children_end_with_it",
    "a_decommit_under_a_dying_mapper_keeps_the_books", "shared_pi_owner_death", "a_boot_image_file_is_streamed_without_a_copy",
    "a_process_holds_twenty_thousand_handles", "a_port_wakes_the_most_recent_waiter",
    "a_runaway_rt_thread_does_not_hang_the_system",
    "launcher_gives_each_program_its_own_account_on_memfsd", "rt_ring_carries_records_over_futex_and_port_doorbells", "a_thread_killed_before_it_ran_runs_no_user_code",
    "a_write_larger_than_one_grant_is_written_whole",
    "unrelated_families_do_not_contend",
    "a_write_larger_than_one_grant_is_written_whole_when_the_server_gives_leave_in_part"] + MOVED_FROM_B["f"]

# Shard g (the sockets epic's gate, 2026-12-27, runs 52096017343 to 52105621746: `kernel (smoke a)` was cut at its 10 minutes in one of the last three runs and took 9 m 8 s to 9 m 22 s in the others,
# 3.6 to 4.3 minutes of build and 303 to 308 s of guest time, 330 s of boot): 48 of the heavier tests of what was left of shard a, 75 of its 199 s on a developer's machine (seven of them swap tests that need no machine before them), and the two that need the fetched
# sources (`two_sqlite_writers_keep_the_database_whole` 19 to 22 s on the runner, `open_posix_fork_cases_match_the_host`); the same list is in `init/src/bin/suite.rs`. None of them is a test whose marker a boot of
# shard a looks for (the disks, the interrupt object, the transcripts, the I/O faults, the volume manager and the file server), a lock-census test, a fresh-machine test, or a user of the images of the
# hello, conformance and fuzzer programs, so the shard's checks are the plain ones, as shard f's. The tests carry `fetch_the_program_image` with them.
SHARD_G_TESTS = [
    "scheduling_calls_obey_the_jobs_priority_limit", "open_posix_scheduling_cases_pass",
    "two_sqlite_writers_keep_the_database_whole", "open_posix_fork_cases_match_the_host", "what_a_holder_does_to_a_socket_after_fork_is_seen_by_the_other",
    "a_started_program_uses_every_descriptor_it_inherits", "a_program_has_no_working_directory_but_its_bundles", "a_c_program_shares_status_flags_between_processes", "unixd_keeps_handles_and_refuses_what_is_not_theirs",
    "a_start_refused_for_the_bundle_leaks_no_handle", "random_service_gives_seeded_distinct_bytes", "a_c_program_uses_unix_sockets_as_linux_does",
    "a_c_program_passes_descriptors_over_unix_sockets_as_linux_does", "a_memfd_mapped_by_another_job_is_not_shrunk", "a_socket_queued_in_itself_is_collected",
    "unixd_keeps_a_record_and_hands_its_claim_in_turn", "a_connect_to_a_full_listener_waits_for_an_accept", "a_shared_description_sent_into_its_own_queue_is_collected",
    "large_messages_and_spawns_take_pools_only_per_batch", "a_c_program_sets_close_on_exec_on_every_call_that_makes_a_descriptor",
    "a_program_in_a_new_scope_has_a_run_of_its_own", "a_job_in_the_default_confined_namespace_uses_the_sessions_run",
    "a_reader_sees_the_end_when_an_exec_ed_writer_exits", "a_listener_passed_to_a_worker_accepts", "collector_is_not_starved",
    "four_processes_accept_from_one_unix_listener", "handles_never_received_are_closed", "killing_a_fork_child_leaks_nothing",
    "closing_the_channel_of_the_last_of_many_jobs_reaps_that_jobs_end", "a_job_tree_of_thousands_is_made_and_freed",
    "port_wait_sees_socket_data_and_object_wait_works_on_a_port", "a_blocked_reader_wakes_when_data_arrives", "an_unmap_held_off_by_a_replace_waits_and_succeeds",
    "threads_created_but_not_run_when_the_process_ends", "a_fault_on_a_range_being_replaced_waits_and_sees_the_new_mapping",
    "a_memory_pressure_drop_holds_off_the_calls_that_would_race_it", "a_map_into_a_range_being_replaced_waits_for_the_replace",
    "a_forked_private_mapping_over_a_pagers_file_lets_it_go", "memfsd_frees_an_unlinked_file_after_a_forked_private_mapping", "memfsd_refuses_both_ends_of_one_channel",
    "a_write_all_refused_for_quota_fails_at_once_with_one_call", "a_stack_longer_than_a_slice_is_built_and_freed_in_slices", "a_full_listener_holds_the_open",
    "a_full_machine_drops_cache_before_refusing", "a_file_is_mapped_only_with_may_wait", "cat_of_an_image_file_sends_no_read_message",
    "a_sealed_memfd_passed_to_a_child_cannot_be_changed_by_the_parent", "unixd_parked_states_are_charged_to_the_maker_not_the_server", "a_port_limit_keeps_n_running",
    "memfsd_quotas_and_connection_limit", "kernel_stack_slots_are_trimmed_when_idle", "a_supply_from_a_swapped_source_waits_for_the_swap_read",
    "a_supply_from_a_swapped_source_fails_with_the_swap_reads_failure", "a_supply_from_a_swapped_source_ends_with_the_swap_areas_death",
    "a_supply_from_a_swapped_source_ends_when_the_supplier_is_interrupted", "a_supply_does_not_read_a_swapped_source_page_the_destination_has",
    "a_swapped_page_needs_no_flag", "a_swapped_out_strings_vmo_is_taken", "a_rig_that_ends_before_its_body_gives_back_what_it_made"]
# Shard h (the same gate: `kernel (smoke c)` was cut at its 10 minutes in two of its last three runs: 305 s of guest time in 32 tests, 31 s of them one wait for the clock): 13 of shard c's 30 tests,
# the other half by the runner's time (`volmgr_retries_a_busy_device_and_publishes_only_mounted_volumes` stays in c with its check, and so does `a_fork_with_100000_handles_works`, which failed in h
# on its first boot: it asks for a handle in a slot above 65,536 and found one below, in a table that had not been through `process_clone_handles_takes_windows_in_slices` first).
# The same list is in `init/src/bin/suite.rs`.
SHARD_H_TESTS = [
    # (SGN9's chain of execs, moved from shard a on 2026-12-30: run 52770927033)
    "a_chain_of_100_execs_holds_one_process",
    # (from shard f: smoke f took 561 of its 600 s on the sockets epic's gate, run 52423673952, this test 83 s of its 134 s of guest time; smoke h took 285 s)
    "memfsd_tmp_is_sized_from_the_ram_of_the_machine",
    "launcher_gives_each_program_its_own_account_on_fsd", "a_store_through_a_shared_mapping_reaches_the_disk",
    "memfsd_survives_memory_pressure_from_quota_legal_clients", "fsd_a_full_volume_is_no_space_and_the_space_comes_back",
    "a_c_program_uses_eventfd_timerfd_and_signalfd", "mappings_per_process_are_bounded", "process_clone_handles_takes_windows_in_slices",
    "a_replace_over_a_killed_unmappers_regions_takes_them_over", "a_writer_is_measured_while_another_reads_uncached_data",
    "a_holder_of_a_range_runs_at_its_waiters_priority"] + MOVED_FROM_B["h"]

# Shard m (the sockets epic's gate, 2026-12-28: smoke f ran 587 of its 600 s): the tests of what was shard f that run after its longest (`memfsd_tmp_is_sized_from_the_ram_of_the_machine`), all but the first
# 16 s of them, 66 of f's 145 s of guest time on a developer's machine (the same list is in `init/src/bin/suite.rs`). None of them is a test whose marker a boot of shard a looks for, as f's.
SHARD_M_TESTS = [
    "a_handler_is_given_the_interrupted_calls_context",
    "a_spinning_thread_runs_a_handler", "two_threads_signalling_a_third_lose_nothing", "a_signal_between_the_check_and_the_sleep_is_not_lost", "a_sleeping_read_and_a_contended_mutex_take_no_sleep_list", "a_c_programs_asynchronous_signals_are_as_the_hosts", "a_cancelled_thread_runs_its_cleanups", "open_posix_signal_cases_pass",
    "a_signal_onto_a_stack_whose_pager_is_silent_stops_only_that_thread", "fp_and_vector_registers_survive_a_handler", "a_fault_in_one_thread_leaves_the_others_running", "fork_works_with_a_signal_thread",
    "a_fork_inside_a_handler_returns_in_both", "a_fork_over_a_kept_call_leaves_it_to_the_parent", "a_second_signal_during_the_return_is_handled", "a_program_that_catches_nothing_has_no_signal_thread", "a_fault_in_the_signal_thread_ends_the_process", "a_c_programs_fault_handlers_are_as_the_hosts", "alarm_stops_a_loop", "a_step_of_the_clock_wakes_an_absolute_sleeper_on_time", "the_wall_clock_costs_no_system_call", "date_prints_the_hosts_day",
    "killed_fence_sleeper_leaves_the_family_list", "a_kernel_copy_into_a_range_being_replaced_waits_for_the_replace",
    "a_replacer_runs_at_the_priority_of_the_faulter_that_waits_for_it", "a_protect_held_off_by_a_replace_waits_and_succeeds",
    "a_replace_held_off_by_an_unmap_waits_and_succeeds", "a_decommit_runs_at_the_priority_of_the_call_it_holds_off",
    "a_killed_holder_frees_its_locks_and_the_waiter_is_granted", "two_threads_waiting_for_two_locks_each_get_their_own", "fork_with_a_private_file_mapping",
    "a_cut_under_a_forked_private_mapping", "a_forked_child_and_its_parent_call_one_server_with_no_id_scheme", "fork_in_a_threaded_process_is_refused",
    "waitpid_for_a_continue_waits_for_the_event", "sigwait_waits_for_the_raise_with_no_tick", "a_fork_after_threads_end_succeeds_first_time",
    "two_processes_opening_one_new_named_semaphore_both_see_it_whole", "memd_ends_only_a_marked_hog",
    "a_cached_read_of_a_file_by_the_c_library_is_one_system_call", "a_stream_read_makes_progress_over_a_capped_cache_and_returns_an_interrupt",
    "fsd_trims_its_cache_on_low", "a_cache_miss_does_not_stall_other_clients", "proc_meminfo_shows_commit_cache_and_swap",
    "a_two_gib_sparse_vmo_is_mapped_touched_and_given_back", "notices_run_off_the_call_tail", "a_dirty_mapped_page_is_never_dropped",
    "a_closed_pager_vmo_leaves_no_family_behind", "the_frame_ledger_is_exact_while_processes_are_torn_down",
    "an_interrupt_reaches_a_quiet_futex_sleeper_on_another_hart", "suspended_rises_only_when_the_thread_has_stopped",
    "a_thread_suspended_and_killed_in_a_call_ends", "a_thread_spawned_during_a_job_channel_install_is_covered",
    "a_refused_job_channel_install_changes_nothing", "a_hart_offline_racing_a_pinned_creation_has_one_winner", "a_kill_storm_on_a_channel_loses_no_message",
    "consoled_holds_a_stalled_clients_lines_until_it_reads", "consoled_loses_no_output_to_a_spent_quota",
    "a_hangup_signals_the_foreground_and_the_console_waits_for_its_owner",
    "an_idle_shell_makes_no_system_call_for_ten_seconds", "a_background_reader_stops_with_sigttin", "a_reader_that_loses_the_terminal_stops", "a_background_writer_stops_under_tostop", "sh_reports_no_memory_when_it_cannot_watch_a_pipe",
    "a_net_call_with_no_deadline_waits_for_the_stack", "thousands_of_threads_come_and_go", "a_disk_file_reads_the_same_through_read_and_a_mapping",
    "a_store_during_writeback_is_written_again", "an_unlinked_disk_file_keeps_its_data_for_the_holder_of_its_vmo", "a_read_only_open_cannot_write",
    "fsd_cache_stays_within_its_limit", "fsd_cache_is_bounded_by_its_job", "a_write_larger_than_the_dirty_budget_is_written_whole",
    "a_fast_writer_waits_for_the_disk_and_finishes", "two_writers_over_the_limit_both_finish",
    "a_granted_writer_that_is_killed_does_not_hold_up_the_second_writer", "two_writers_asking_together_over_the_limit_both_finish",
    "a_writer_at_its_jobs_limit_copies_a_file_larger_than_the_limit", "a_steady_writer_does_not_starve_another_of_room",
    "an_append_refused_by_the_budget_is_tried_again_and_lands_once", "a_cached_stream_read_is_measured_against_a_plain_copy",
    "a_busy_program_at_20_does_not_hold_up_a_page_in", "fsd_lets_go_of_a_file_when_its_last_mapping_goes", "a_cut_file_never_shows_old_blocks",
    "killing_fsd_fails_the_mapped_reader_with_a_pager_fault", "read_requests_are_bounded_by_quota_alone",
    "an_entry_threads_tls_block_leaves_the_list_with_it", "large_static_tls_is_per_thread", "a_rust_thread_local_is_per_thread", "a_tls_module_added_later_reaches_every_thread", "a_tls_module_under_a_refused_allocation_is_not_installed", "a_c_programs_thread_locals_are_per_thread", "pthread_create_under_a_refused_tls_allocation_fails_with_eagain",
    "a_handler_runs_while_its_write_waits_for_room", "an_interrupted_file_write_is_never_sent_twice", "four_nested_file_calls_in_handlers_lose_none", "ten_siglongjmps_out_of_a_blocked_read_still_hear_signals", "an_interrupt_between_netds_read_and_its_answer_loses_no_connection", "a_handler_may_allocate_while_the_heap_is_busy", "a_c_programs_blocking_calls_end_as_the_hosts_under_a_handler"]


# Shard i (the second round, 2026-12-27, the sockets epic's gate, run 52116714279: `kernel (smoke d)` was cut at its 10 minutes, 213 s of build and 342 s of boot, 325 s of guest time in 31 tests): the swap tests
# and the heavier of the rest, half of shard d's time (74 of the 151 s of a developer's machine); the same list is in `init/src/bin/suite.rs`. The tests carry `fetch_the_program_image` with them.
SHARD_I_TESTS = [
    "a_fork_child_on_swap_sees_its_snapshot", "a_server_out_of_memory_refuses_and_lives", "request_daemons_out_of_memory_refuse_and_live", "memfsd_renames_under_memory_pressure_lose_nothing", "a_c_programs_mmap_rounds_leak_no_objects",
    "pi_lock_and_unlock_against_a_word_that_keeps_changing_finish_and_a_deadline_ends_the_lock",
    "a_machine_filled_from_several_jobs_is_refused_at_calls_and_no_page_fails", "a_swap_read_waits_for_its_window_page",
    "a_read_request_reads_swapped_pages_with_no_thread_waiting", "swapd_death_fails_only_the_pages_on_swap"] + MOVED_FROM_B["i"]
# Shard j (the same gate: `kernel (smoke a)` took 534 s, 230 s of build and 262 s of boot, 234 s of guest time in 760 tests, 330 s of boot in the run before): 343 of what was left of shard a,
# 58 of its 125 s on a developer's machine, picked by their time from one profile (`OS_PROFILE`) of the boot of a. None of them is a test whose marker a boot of shard a looks for (the disks, the interrupt
# object, the transcripts, the I/O faults, the volume manager, the file server, the clock service, the PCI tests), a test that makes the IOMMU fault on purpose, a test that needs a fresh machine or takes it
# down, a user of the images of the hello, conformance and fuzzer programs (shard a fetches them), a test about what the whole run left behind (`*_left_*`, `survives_init`), or a Lua test, so the
# shard's checks are the plain ones, as shard g's. The same list is in `init/src/bin/suite.rs`.
SHARD_J_TESTS = [
    # (from shard m: smoke m took 512 s without its Open POSIX cases, run 52770927033; this test 69 s of it)
    "fsd_out_of_memory_refuses_and_lives",
    # (SGN's signal and exec tests, moved from shard a on 2026-12-30: run 52770927033)
    "a_shell_job_that_execs_is_waited_for_to_its_end", "ten_thousand_queued_signals_arrive_in_order",
    "handle_calls_take_no_memory_lock", "object_calls_take_no_global_lock", "object_create_and_close_take_no_global_lock", "section_ends_take_no_heap",
    "ledger_charges_take_no_global_lock", "process_churn_takes_no_ancestor_job_lock", "ledger_paths_take_no_job_lock", "user_copies_take_no_global_lock",
    "full_path_calls_take_no_thread_table_lock", "switches_and_wakes_take_no_global_lock", "vmo_calls_take_no_global_lock", "faults_take_palloc_only_per_batch",
    "entropy_per_hart_covers_process_map", "copies_take_heap_only_per_batch", "a_handle_closed_by_a_sibling_mid_call_is_bad_handle",
    "channel_call_times_out_but_the_request_was_sent", "wait_and_call_argument_edges", "child_exit_code_and_terminated_signal", "reply_and_wait_write_limits",
    "a_killed_callers_request_is_withdrawn", "reply_and_wait_of_a_killed_server_stops_waiting", "pairs_on_different_harts_share_no_lock",
    "a_put_back_message_wakes_a_second_reader_to_take_it", "a_kernel_call_that_meets_an_absent_page_is_made_again_by_the_kernel",
    "a_vmo_write_over_absent_pages_asks_the_pager_once", "programs_are_placed_at_random", "the_system_library_is_in_every_process", "a_launched_program_holds_no_root",
    "debug_calls_need_a_debug_resource", "child_faults_are_contained", "parent_and_child_talk", "process_suspend_stops_a_spinner_and_resume_restarts_it",
    "process_suspend_stops_every_thread_on_every_hart", "killing_one_process_leaves_other_harts_quiet", "an_idle_hart_is_not_kicked_for_a_process_that_ran_there",
    "a_stopped_process_with_parked_threads_is_killed_without_a_resume", "a_process_can_stop_itself", "a_stopped_process_whose_wait_ends_stays_parked_until_resumed",
    "a_stopped_process_can_be_killed_and_suspend_needs_the_kill_right", "many_children_do_not_leak", "thread_limit_and_slots_are_reused",
    "the_last_thread_sets_the_exit_code", "many_threaded_children_do_not_leak", "kill_a_process_that_is_creating_threads", "closing_many_handles_wakes_no_bystander",
    "kill_a_child_whose_threads_never_ran", "kill_a_child_with_blocked_and_spinning_threads", "closing_handles_early_and_kill_on_close",
    "a_thread_made_by_the_parent_faults_or_exits", "threads_started_at_the_entry_each_read_their_own_argument", "fp_state_is_private_to_each_thread_and_process",
    "vector_state_is_private_to_each_thread_and_process", "wake_baseline_bystanders_and_counters", "port_waiters_are_not_woken_by_unrelated_syscalls",
    "futex_sleepers_are_not_woken_by_unrelated_syscalls", "socket_half_close", "port_oneshot_rearm_and_many_bindings", "an_edge_binding_reports_each_arrival",
    "instruction_counts_report", "several_waiters_on_one_port_are_woken_in_turn", "a_call_takes_no_global_lock", "pi_futex_bounds_inversion",
    "pi_futex_owner_death_poisons", "pi_futex_argument_errors", "a_pi_unlock_after_a_give_up_stays_in_user_mode", "shared_futex_wakes_across_processes",
    "a_cloned_shared_region_shares_its_futex", "requeue_moves_waiters", "a_requeued_sleeper_is_not_put_back_by_an_event", "futex_times_out_not_early",
    "futex_wake_counts_and_fifo", "kill_a_futex_waiter", "once_and_semaphore", "io_maps_take_palloc_only_per_batch",
    "the_frame_ledger_balances_with_a_live_iommu_domain", "iommu_unit_lock_per_submission", "every_driver_job_has_finite_io_limits", "a_child_reads_a_socket_to_the_end",
    "socket_memory_is_bounded", "an_object_takes_65536_bindings_and_no_more", "a_port_with_many_packets_is_destroyed_in_steps",
    "a_pipe_write_of_pipe_buf_never_interleaves", "a_writer_whose_buffer_waits_for_a_pager_does_not_hold_the_reserve",
    "a_socket_queued_in_itself_through_its_own_rights_is_collected", "dead_port_bindings_vanish_at_once", "a_port_with_no_limit_wakes_one_per_item",
    "port_wait_many_leaves_everything_on_a_bad_buffer", "a_channel_capacity_is_set_and_charged_per_message", "launcher_spawns_a_program_from_the_boot_image",
    "the_process_handle_the_launcher_returns_cannot_manage", "the_launcher_refuses_bad_images_and_requests_without_leaks", "the_shell_charges_the_program_that_asked",
    "a_launcher_started_program_is_charged_to_a_job_of_its_own", "the_launcher_refuses_a_program_built_for_another_abi", "memfsd_serves_the_boot_image",
    "a_socket_node_outlives_its_owner_and_refuses", "a_directory_without_create_refuses_a_bind", "open_of_a_socket_node_is_enxio",
    "memfsd_tmp_is_the_only_writable_place", "memfsd_rename", "memfsd_takes_symlinks_up_to_4095_bytes", "memfsd_paths_cannot_escape_a_directory_handle",
    "memfsd_rights_only_shrink", "memfsd_protocol_violations", "registry_publish_open_unavailable_and_views", "an_open_of_a_service_not_started_waits_for_it",
    "a_client_reconnects_across_a_restart_with_no_retry", "an_open_of_a_hidden_name_is_not_found_at_once", "unpublish_closes_waiting_opens",
    "memfsd_accounts_confine_a_client", "memfsd_account_file_bytes_stop_a_child_and_not_its_starter", "memfsd_a_file_of_an_ended_program_passes_to_its_starter",
    "account_file_bytes_above_the_parents_are_bad_request", "launcher_program_accounts_nest_under_the_account_they_were_made_from",
    "memfsd_takes_more_than_200_connections_from_one_client", "a_tmp_file_stops_at_its_accounts_bytes", "a_write_to_tmp_is_one_system_call_at_any_offset",
    "a_tmp_file_grown_by_messages_then_streamed_reads_whole", "a_c_program_uses_the_streams_of_its_standard_files",
    "the_next_program_on_a_terminal_reads_what_follows_the_end_of_file_byte", "an_open_refused_for_room_takes_the_neighbours_spare",
    "an_open_is_charged_to_the_openers_job", "a_client_at_its_job_limit_cannot_make_a_server_spend_by_opening", "a_server_out_of_memory_still_answers_open",
    "a_client_that_keeps_duplicates_meets_the_files_account", "a_writable_open_counts_a_writer_before_the_client_makes_its_stream",
    "an_unlinked_file_opened_and_not_yet_streamed_keeps_its_data", "a_kept_handle_keeps_an_unlinked_file_held_and_charged",
    "an_open_whose_stream_is_refused_leaves_the_server_balanced", "a_read_only_open_cannot_make_a_write_stream", "a_duplicate_has_no_commit_resize_or_wait",
    "memfsd_refuses_endpoints_it_cannot_serve_and_orphans", "memfsd_rights_are_checked_op_by_op", "memfsd_unlinked_open_files_live_until_closed",
    "memfsd_hands_out_programs_the_launcher_can_run", "memfsd_gives_each_file_its_own_vmo", "memfsd_get_vmo_answers_for_every_regular_file", "get_vmo_has_execute_by_the_exec_form_and_the_connections_right_alone",
    "a_relro_page_cannot_be_written",
    "a_start_from_a_silent_pager_stops_nobody",
    "a_program_loaded_from_the_disk_forks",
    "a_connection_without_execute_cannot_run_what_it_reads",
    "execve_and_posix_spawn_of_a_file_without_x_are_eacces",
    "a_running_programs_file_refuses_a_writer",
    "a_file_open_for_writing_refuses_to_run",
    "a_running_program_can_be_replaced_by_rename",
    "the_file_can_be_written_when_the_last_instance_ends",
    "a_program_written_closed_and_run_over_and_over_is_never_busy",
    "memfsd_a_private_child_lets_the_file_grow_and_be_cut", "a_file_reads_the_same_through_read_write_and_a_shared_mapping", "an_unlinked_mapped_file_keeps_its_data",
    "a_vmo_mapped_by_a_stranger_still_cannot_be_shrunk", "memfsd_holds_each_client_account_to_a_file_bytes_quota", "memfsd_exits_when_every_client_is_gone",
    "a_cycle_of_channels_is_freed_by_the_collector_and_no_call_pays_for_a_pass", "a_creation_short_of_room_takes_no_second_section", "a_call_that_reaps_at_its_send_takes_no_second_section", "a_call_that_reaps_as_it_takes_its_reply_takes_no_second_section", "a_thread_joined_at_its_jobs_limit_can_be_made_again", "threads_that_end_together_are_uncharged_one_a_hart_at_most", "a_cpu_timer_set_on_an_ending_thread_fires", "a_threads_cpu_time_never_steps_back_as_it_ends", "job_syscalls_check_handles_rights_and_arguments", "object_get_info_topics",
    "a_real_time_thread_stays_responsive_while_hogs_run_and_a_normal_one_does_not", "the_real_time_latency_check_fails_when_the_kernel_is_late", "a_program_lowered_to_one_process_gets_eagain_from_fork",
    "a_c_programs_mmap_is_enomem_at_its_jobs_limit", "job_limits_stop_a_process_bomb_and_usage_comes_back", "job_limits_stop_a_thread_bomb",
    "vmo_decommit_takes_windows_in_slices", "a_store_and_a_copy_during_a_snapshot_walk_wait_for_it", "a_snapshot_whose_source_changes_while_it_is_made_succeeds",
    "process_map_takes_windows_in_slices", "process_map_replace_takes_windows_in_slices", "process_protect_takes_windows_in_slices",
    "process_unmap_takes_windows_in_slices", "handle_close_takes_windows_in_slices", "process_kill_takes_windows_in_slices", "a_dead_processs_handle_blocks_leave_the_bag_before_terminated", "process_resume_takes_windows_in_slices",
    "job_set_sched_takes_windows_in_slices", "job_set_sched_caps_the_subtree_and_no_other_thread", "a_decommit_under_way_holds_off_a_second_decommit",
    "a_decommit_under_way_holds_off_a_set_size", "a_decommit_under_way_holds_off_a_child", "the_main_stack_grows_to_8_mib",
    "stack_growth_past_the_quota_ends_the_process", "a_program_with_a_64_mib_data_segment_runs", "prot_none_is_a_guard_page", "partial_munmap_gives_the_pages_back",
    "two_servers_never_name_a_file_alike", "fork_children_see_a_snapshot_and_write_privately", "fork_keeps_200_children_alive", "fork_while_writing_sees_one_instant",
    "a_chain_of_1000_snapshots_reads_its_root", "a_shared_anonymous_mapping_is_shared_after_fork", "fork_shares_file_offsets", "a_failed_exec_keeps_every_descriptor",
    "a_c_program_uses_pidfd_and_waitid_as_linux_does", "an_epoll_set_hears_a_child_end_through_its_pidfd", "a_pidfd_passed_to_a_started_program_works_there", "a_pidfd_passed_to_a_registered_program_signals_through_the_process_server",
    "a_c_program_uses_memfd_and_its_seals_as_linux_does", "a_nonblocking_pipe_write_is_all_or_eagain",
    "unixd_commits_whole_and_a_killed_holder_leaves_a_consistent_record", "a_unix_stream_moves_a_mebibyte_with_no_message_to_a_server",
    "a_c_program_given_only_descriptor_1_has_dead_ends_at_0_and_2", "a_c_program_given_no_bundle_has_dead_ends_at_0_1_and_2", "a_c_programs_closed_numbers_are_free_and_its_dead_ends_are_not_handed_on",
    "a_program_given_a_bundle_prints_to_its_pipe", "every_starter_gives_descriptor_1_the_same_way", "a_c_program_with_tty_in_its_environment_has_no_terminal_on_a_pipe", "a_spawn_request_with_stream_handles_is_refused_and_one_with_no_bundle_runs", "a_launcher_never_reads_a_bundle", "a_program_that_dies_before_reading_its_bundle_leaks_nothing", "a_spawned_childs_output_continues_the_parents_offset",
    "a_process_killed_while_writing_leaks_no_shared_offset", "a_server_reply_to_a_timed_out_call_is_counted_as_caller_gone",
    "a_server_whose_reply_is_refused_for_quota_answers_quota_and_keeps_the_connection", "socket_set_watermark_gates_readable_and_checks_its_arguments",
    "object_wait_bytes_checks_its_arguments_and_waits_at_its_own_count", "a_resume_raises_resumed_and_an_edge_binding_hears_it_once",
    "a_pipe_fills_to_its_capacity_and_a_page_read_makes_room", "a_strings_vmo_is_legal_tender_whatever_backs_it", "a_stalled_strings_pager_ends_with_its_client",
    "a_read_request_returns_what_vmo_read_gives_at_any_offset_and_length", "a_cancelled_read_request_returns_its_memory",
    "a_fork_at_the_jobs_page_limit_is_enomem_and_leaves_nothing", "a_c_programs_malloc_is_null_at_its_jobs_limit_not_a_fault", "a_c_program_names_its_threads",
    "pressure_rises_and_falls_with_the_commit", "swap_attach_and_done_check_their_arguments", "thirty_two_swap_areas_attach", "memd_connection_classes_are_enforced",
    "a_cached_read_of_a_file_is_one_stream_readv", "a_ring_peer_that_dies_wakes_the_sleeper_through_the_same_binding", "procd_lists_more_than_a_page_of_programs",
    "a_proc_file_read_a_byte_at_a_time_is_one_rendering", "stat_of_proc_renders_nothing", "many_open_proc_files_meet_the_openers_account",
    "a_parked_meminfo_open_survives_its_client_and_memd", "consoled_holds_no_process_handle",
    "a_parent_handler_can_kill_a_child_that_took_an_illegal_instruction", "a_fault_is_delivered_while_the_job_is_at_its_kernel_byte_limit",
    "next_reaches_the_job_channel_and_closing_the_handle_is_next", "a_process_killed_with_a_pending_exception_leaks_nothing_and_a_closed_channel_is_skipped",
    "a_pager_serves_a_vmo_to_a_reader_in_another_process", "a_pager_need_is_its_threads_own",
    "a_store_through_a_mapping_makes_a_pager_page_dirty_and_writeback_cleans_it", "killing_a_reader_waiting_for_a_pager_leaks_nothing",
    "a_full_pager_channel_is_written_when_the_pager_reads", "a_destroyed_pagers_waiters_leave", "pager_request_once_per_page_on_four_harts",
    "a_dead_pagers_waiters_are_answered_at_its_close", "refused_commit_helps_the_drain", "refused_clone_helps_the_drain", "close_returns_before_the_drain",
    "a_supply_held_off_part_way_waits_and_finishes", "a_supply_held_off_by_a_decommit_waits_and_finishes", "a_supplier_killed_in_its_wait_wakes_the_sources_sleepers",
    "a_suspended_supplier_does_not_keep_the_source_marked", "aging_refaults_a_used_page", "suspend_and_state_calls_check_their_arguments_and_rights",
    "job_memory_limits_stop_a_hog_and_are_credited_back", "a_jobs_credit_follows_its_terminated_signal",
    "a_jobs_no_processes_signal_rises_when_its_last_descendants_credit_is_done", "a_chain_of_processes_each_holding_the_next_ends_without_nesting",
    "a_confined_program_cannot_hold_much_uncharged_kernel_memory", "the_frame_ledger_balances_while_memory_is_held_and_after_it_is_given_back",
    "job_kill_ends_every_process_below_and_forbids_more", "dma_runs_are_allocated_and_freed_repeatedly", "an_unread_request_is_withdrawn_with_its_handles",
    "a_timed_out_call_the_server_never_read_leaves_nothing_behind", "its_handles_come_back", "a_timed_out_call_the_server_read_says_so",
    "a_resumed_call_that_times_out_never_loses_handles_it_says_came_back", "a_pending_register_write_slows_only_its_own_thread",
    "a_suspended_waiter_takes_no_global_lock", "incidental_work_has_its_own_paths", "registry_calls_take_no_global_lock", "private_futex_calls_take_no_global_lock",
    "shared_futex_takes_no_global_lock", "slow_returns_and_traps_take_no_global_lock", "thread_state_calls_take_no_global_lock",
    "process_kill_of_a_created_process_returns_before_its_teardown", "a_lowered_job_maximum_caps_a_racing_thread_set_sched", "admin_calls_take_no_global_lock",
    "a_hart_offline_short_of_identities_changes_nothing", "pager_faults_take_no_global_lock", "snapshot_faults_take_no_global_lock",
    "vmo_write_after_close_is_linearised_at_lookup", "thread_priority_is_bounded_by_the_job", "thread_stacks_are_charged_to_the_job_and_credited_back",
    "stream_buffers_are_charged_to_the_client", "a_pair_at_the_jobs_limit_is_refused_at_creation", "a_writer_at_the_readers_quota_waits_for_its_read",
    "one_socket_two_one_shot_bindings", "stream_pipe_numbers", "bystander_cost_of_sleeping_bindings", "stream_budgets_with_256_objects_and_192_kib",
    "rng_seeds_through_the_iommu", "a_process_ending_with_spawned_threads_leaks_nothing", "thread_spawn_into_another_process_provisions_the_stack_there",
    "thread_spawn_gives_every_stack_back", "threads_until_the_commit_runs_out_get_no_memory", "futex_wait_never_answers_no_memory",
    "every_creating_call_names_its_payer", "a_job_policy_denies_a_kind_to_the_job_and_below", "a_job_under_the_policy_cannot_run_what_it_wrote",
    "timer_fires_after_its_deadline", "a_periodic_timer_counts_missed_expiries", "a_closed_timer_never_fires", "a_cpu_timer_fires_after_the_cpu_time_not_the_wall_time",
    "a_process_cpu_timer_counts_all_its_threads", "a_suspended_threads_cpu_timer_waits_for_it", "a_cpu_timer_fires_once_when_its_subject_ends",
    "a_periodic_cpu_timer_counts_periods_of_cpu_time", "a_thread_cpu_timer_fires_when_its_process_is_killed", "cpu_timers_are_limited_by_the_jobs_memory",
    "a_process_that_ends_with_armed_timers_leaves_nothing", "a_refused_creation_asks_for_a_pass_and_the_retry_meets_what_it_freed",
    "job_quotas_stop_an_object_and_an_ipc_hog_and_everything_comes_back", "a_stalled_pager_holds_only_its_request", "closing_a_read_request_frees_it",
    "a_long_read_is_a_sequence_of_requests", "a_load_reads_a_clients_image_as_requests_and_a_dropped_load_leaves_nothing", "a_read_request_ends_with_its_pager",
    "a_hundred_forks_do_not_deepen_the_chain", "an_unwritten_page_of_a_forked_copy_comes_from_the_pager_after_a_reclaim",
    "a_server_that_maps_a_clients_pager_memory_is_told_not_stopped", "two_processes_append_whole_records", "a_killed_appender_lets_the_next_one_in",
    "a_pwrite_past_the_end_does_not_split_an_append", "a_low_holder_runs_at_the_third_waiters_priority",
    "a_waiter_behind_the_first_raised_by_a_donation_raises_the_holder", "a_waiter_behind_the_first_raised_by_thread_set_sched_raises_the_holder",
    "a_store_to_a_clean_page_waits_for_the_servers_grant", "a_budget_refusal_ends_the_write_and_never_the_mapped_store_that_waits_for_the_same_page",
    "a_refused_grant_is_no_space_at_the_write", "a_server_writing_its_own_file_never_waits", "a_failed_writeback_leaves_the_page_dirty_and_ends_the_grant_wait",
    "a_writer_pays_for_the_pages_it_dirties", "a_second_writer_of_a_dirty_page_pays_nothing", "a_clean_page_is_the_servers_again",
    "an_unpaid_page_dirtied_by_a_second_job_leaves_the_first", "a_write_at_the_limit_answers_at_once_and_says_if_unwritten_pages_hold_the_room",
    "a_write_refused_above_the_writers_job_counts_the_pages_below_the_level", "a_write_that_has_written_returns_the_short_count_and_does_not_wait",
    "a_grant_ahead_of_many_pages_is_one_call_and_lets_writes_through", "a_large_append_that_needs_a_grant_is_one_piece", "a_large_append_among_many_small_ones_finishes",
    "a_write_past_the_grant_waits_for_the_server", "a_thousand_small_appends_inside_one_grant_send_one_request", "a_load_past_the_end_of_a_mapped_file_faults",
    "a_growing_write_asks_for_the_old_tail_page_at_most", "cut_then_grow_reads_zeros", "a_pager_that_keeps_old_bytes_cannot_show_them_after_a_cut_and_regrowth",
    "a_hole_of_a_gibibyte_reads_zeros_with_no_request", "a_store_into_a_hole_waits_for_the_grant_and_the_writer_pays",
    "a_written_back_page_above_a_hole_is_asked_for_again_after_a_decommit", "the_servers_own_write_into_a_hole_never_waits_for_itself",
    "the_servers_own_pwrite_past_the_end_with_a_reclaimed_tail_never_waits", "a_read_request_ends_short_with_a_cut_file", "a_read_request_ends_with_a_destroyed_vmo",
    "a_read_request_ends_when_a_mapping_drops_the_last_reference", "a_read_request_ends_when_a_childs_close_frees_its_pager_parent",
    "fsd_validates_the_file_bytes_of_an_account_and_ignores_them", "devd_serves_null_and_zero", "devd_urandom_does_not_stall_its_other_clients",
    "init_exiting_with_a_pager_and_its_waiting_requests_open_ends_them"]
# Shard l (the same gate: `kernel (smoke b)` took 486 s, 166 s of build and 288 s of boot, 272 s of guest time in 64 tests; `k` is the kernel-only boot's letter): 14 of the network tests, 118 of shard b's 246 s on
# a developer's machine (the four-process accept tests, the C programs of the sockets epic, the stack's faults and its buffers). The five tests that meet a host fixture (the UDP echo, the TCP echo, the TCP
# server, the fetches, the HTTP server: the markers `net_problems` looks for) stay in shard b. The same list is in `init/src/bin/suite.rs`.
SHARD_L_TESTS = [
    "idle_netd_does_not_wake", "netd_work_per_packet_does_not_grow_with_idle_connections", "net_stream_quotas_and_bad_handles", "net_stream_buffers_grow_and_come_back",
    "net_faults_are_survived", "net_children_restart", "net_dhcp_configures_the_interface", "a_clean_end_is_never_taken_for_a_reset",
    "a_lingering_close_waits_for_the_peer_and_leaves_another_holder_alone", "a_signal_ends_a_blocked_recv_accept_and_connect_with_eintr",
    "net_a_c_program_uses_vectors_messages_and_peek_as_linux_does", "four_processes_accept_from_one_listener_and_lose_none",
    "four_processes_accept_connections_whose_clients_wrote_and_closed", "after_a_fork_a_call_that_finds_its_data_makes_no_more_system_calls"]


def is_shard_d_test(name):
    return name in SHARD_D_TESTS


def is_shard_c_test(name):
    return name in SHARD_C_TESTS


def is_shard_f_test(name):
    return name in SHARD_F_TESTS


def is_shard_m_test(name):
    return name in SHARD_M_TESTS


def is_shard_g_test(name):
    return name in SHARD_G_TESTS


def is_shard_h_test(name):
    return name in SHARD_H_TESTS


def is_shard_i_test(name):
    return name in SHARD_I_TESTS


def is_shard_j_test(name):
    return name in SHARD_J_TESTS


def is_shard_l_test(name):
    return name in SHARD_L_TESTS


def is_net_test(name):
    return name.startswith(("net_", "netd_")) or name in ("c_sockets_over_the_stack", "idle_netd_does_not_wake", "two_threads_and_two_handles_see_one_reset", "a_clean_end_is_never_taken_for_a_reset", "so_error_is_taken_once", "a_lingering_close_waits_for_the_peer_and_leaves_another_holder_alone", "a_stack_that_dies_resets_every_connection", "a_blocking_read_that_sleeps_makes_no_port", "a_signal_ends_a_blocked_recv_accept_and_connect_with_eintr", "a_large_receive_buffer_fills_past_64_kib", "a_lingering_close_after_a_clean_finish_does_not_wait", "a_reset_after_the_fin_leaves_the_bytes_and_a_clean_end", "a_fin_raised_after_the_shutdown_is_taken_for_a_reset", "a_listener_waits_for_the_bit_and_nothing_else", "an_edge_triggered_listener_hears_every_arrival", "four_processes_accept_from_one_listener_and_lose_none", "four_processes_accept_connections_whose_clients_wrote_and_closed", "a_child_finishes_its_parents_connection", "a_child_that_exits_leaves_the_parents_connection_alone", "an_exec_ed_program_serves_an_inherited_listener", "an_inetd_style_program_is_served_by_the_connection_at_0_1_and_2", "a_pre_forked_echo_server_serves_every_client_once", "two_processes_receive_from_one_udp_socket_without_spinning", "a_connected_udp_socket_sends_to_the_peer_another_process_gave_it", "after_a_fork_a_call_that_finds_its_data_makes_no_more_system_calls", "a_receive_blocked_here_ends_when_another_process_shuts_the_read_half", "a_started_program_sends_on_a_connected_datagram_socket_with_no_address", "an_accepter_that_dies_after_the_match_loses_no_connection", "a_refused_accept_leaves_the_connection_waiting", "a_stranger_cannot_fill_a_connected_udp_socket", "a_send_to_a_closed_port_is_connection_refused_at_the_next_call")


def shard_required(required):
    """The required tests of this run: the whole list, or the part the shard runs (the kernel's own tests run in both); a slice's part of that."""
    return [n for n in shard_required_of_boot(required) if n not in SUITE_TESTS or in_slice(n)]


def shard_required_of_boot(required):
    names = REQUIRED if required is None else required
    if KPART != "swap":
        names = [n for n in names if n not in SWAP_HALF_ONLY]
    if RELEASE_SUITE:
        names = [n for n in names if n in RELEASE_SUITE_KEEP or n.startswith("lua_upstream_")]
    if SHARD == "x":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_")] + [EXHAUST_TEST]
    if SHARD == "e":
        return list(END_OF_RANGE_REQUIRED)
    names = [n for n in names if n not in (EXHAUST_TEST, "counters_refuse_at_their_end", "counters_stop_at_the_end")]
    if SHARD == "a":
        return [n for n in names if not is_net_test(n) and not is_shard_c_test(n) and not is_shard_d_test(n) and not is_shard_f_test(n)
                and not is_shard_g_test(n) and not is_shard_h_test(n) and not is_shard_i_test(n) and not is_shard_j_test(n) and not is_shard_m_test(n)]
    if SHARD == "l":
        return [n for n in names if is_shard_l_test(n)]
    if SHARD == "m":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_") or is_shard_m_test(n) or n == SHARD_C_PREREQ]
    if SHARD == "j":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_") or is_shard_j_test(n) or n == SHARD_C_PREREQ]
    if SHARD == "i":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_") or is_shard_i_test(n) or n == SHARD_C_PREREQ] + [n for n in MOVED_FROM_B["i"] if n not in names]  # (named: a moved test that does not run is reported)
    if SHARD == "h":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_") or is_shard_h_test(n) or n == SHARD_C_PREREQ] + [n for n in MOVED_FROM_B["h"] if n not in names]  # (named: a moved test that does not run is reported)
    if SHARD == "g":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_") or is_shard_g_test(n) or n == SHARD_C_PREREQ]
    if SHARD == "f":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_") or is_shard_f_test(n) or n == SHARD_C_PREREQ] + [n for n in MOVED_FROM_B["f"] if n not in names]  # (named: a moved test that does not run is reported)
    if SHARD == "d":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_") or is_shard_d_test(n) or n == SHARD_C_PREREQ]
    if SHARD == "c":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_") or is_shard_c_test(n) or n == SHARD_C_PREREQ] + [n for n in MOVED_FROM_B["c"] if n not in names]  # (named: a moved test that does not run is reported)
    if SHARD == "b":
        return [n for n in names if is_shard_b_test(n)]
    if SHARD == "k" and KPART == "threads":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_")] + [SWAP_PREREQ] + BIG_SECOND_HALF
    if SHARD == "k" and KPART == "swap":
        return [n for n in names if n not in SUITE_TESTS and not n.startswith("lua_upstream_")] + [SWAP_PREREQ] + SWAP_HEAVY + LIFECYCLE_HEAVY + SWAP_HALF_ONLY
    if SHARD == "k":
        return [n for n in names if not is_system_test(n) and not (KFAST and n in SLOW_TESTS) and not (KPART == "rest" and n in BIG_SECOND_HALF)
                and not (KPART == "noswap" and n in SWAP_HEAVY + LIFECYCLE_HEAVY)]
    return names


def net_problems(text):
    """The host's view of the network tests (NET-SPEC Q4, Q5): the echo client's verdict and the capture's checksums."""
    found = []
    if SHARD in ("a", "c", "d", "e", "f", "g", "h", "i", "j", "k", "m", "x"):
        return found  # (no network device, and no network tests: shards b and l have them)
    lossy = bool(os.environ.get("OS_NET_LOSSY"))
    if SHARD == "l":
        # (shard l has none of the five tests that meet a host fixture, which stay in shard b: the stack's secret from the random service and the capture's checksums are what is left to look at)
        if os.environ.get("OS_NET") != "0" and "netd: tcp secret from rngd" not in text:
            found.append("the stack did not take its TCP secret from the random service (no 'netd: tcp secret from rngd')")
        return found + pcap_problems()
    if os.environ.get("OS_NET") != "0" and not lossy and "s8: udpecho ready" not in text and "net tests skipped" not in text:
        found.append("the network tests did not run (no marker from the UDP echo test)")
    if os.environ.get("OS_NET") != "0" and ("s8: udpecho ready" in text or lossy) and "netd: tcp secret from rngd" not in text:
        found.append("the stack did not take its TCP secret from the random service (no 'netd: tcp secret from rngd')")
    if "s8: udpecho ready" in text or lossy:
        for l in HOST_NET:
            print(l.replace("##HOSTNET", "host net:", 1))
        res = [l for l in HOST_NET if l.startswith("##HOSTNET udp_echo")]
        if lossy:
            pass  # (the UDP test does not run in lossy mode)
        elif not res:
            found.append("the host UDP client reported nothing")
        elif not res[0].endswith("PASS"):
            found.append(res[0])
        if "s9: tcpecho ready" in text:
            r = [l for l in HOST_NET if l.startswith("##HOSTNET tcp_echo")]
            if not r:
                found.append("the host TCP client reported nothing")
            elif not r[0].endswith("PASS"):
                found.append(r[0])
        if "s9: httpd ready" in text:
            r = [l for l in HOST_NET if l.startswith("##HOSTNET httpd")]
            if not r:
                found.append("the host HTTP client reported nothing")
            elif not r[0].endswith("PASS"):
                found.append(r[0])
        if "s9: fetch|" in text:
            import hashlib
            want = hashlib.sha256(file21()).hexdigest()
            tags = {}
            for l in text.split("\n"):
                if "s9: fetch|" in l:
                    parts = l.strip().split("|", 2)
                    if len(parts) == 3:
                        tags[parts[1]] = parts[2]
            for tag in ("name", "cname", "retry", "addr"):
                line = tags.get(tag, "")
                if "status=200" not in line or "bytes=262144" not in line or ("sha256=" + want) not in line:
                    found.append("fetch %s: %r (wanted the host's digest %s)" % (tag, line, want[:12]))
            if "s9: fetch tests done" not in text:
                found.append("the fetch tests did not finish")
        # T195: the harness started the host fixtures and named their ports on the kernel line, so the tests that use them must have
        # reached them (a skip here would hide a fixture that was never reached; lossy mode runs only the fetch tests of the two)
        if "s9: fetch|" not in text:
            found.append("the fetch tests did not reach the host's HTTP server ('s9: fetch tests done' missing)")
        if not lossy and "s9: host-tcp-server done" not in text:
            found.append("the guest did not reach the host's TCP server ('s9: host-tcp-server done' missing)")
        if "s9: host-tcp-server done" in text:
            r = [l for l in HOST_NET if l.startswith("##HOSTNET tcp_server")]
            if not r:
                found.append("the host TCP server reported nothing")
            elif not r[0].endswith("PASS"):
                found.append(r[0])
        found += pcap_problems()
    return found


def pcap_problems():
    """The packet capture of a boot with the network: every checksum right (NET-SPEC Q5)."""
    found = []
    pcap = os.environ.get("OS_NET_PCAP_USED")
    if pcap and os.path.exists(pcap):
        r = subprocess.run([sys.executable, os.path.join(os.path.dirname(__file__), "net_pcap_check.py"), pcap], capture_output=True, text=True)
        print("host net: capture check:", (r.stdout + r.stderr).strip().splitlines()[-1] if (r.stdout + r.stderr).strip() else "?")
        if r.returncode != 0:
            found.append("the packet capture has wrong checksums: " + (r.stdout + r.stderr).strip()[:300])
    return found


# The host forwards (to the guest's UDP 7777 and TCP 7778) are bound by slirp itself on ports the host's kernel picks
# (`hostfwd=...:0-:PORT`), unless OS_NET_HOSTPORT / OS_NET_TCP_HOSTPORT name them; the harness reads them back from the monitor of
# the QEMU that runs slirp (the guest's, or the slirp QEMU in lossy mode), which listens on a unix socket. A port chosen by binding
# port 0 and closing it could be taken before QEMU bound it (the home smoke of run 46162173974 failed that way on its monitor).
NET_FWD = {"monitor": None, "ports": {}}


def forwarded_port(proto, guest_port):
    """The host port that forwards to the guest's `proto` port `guest_port` on this boot (asked of slirp the first time). Called
    from the output pump, so it never raises: a failed lookup is reported as a host-net failure and gives port 0, on which the
    host's client then fails loudly (and the pump keeps draining QEMU's output)."""
    key = (proto, guest_port)
    try:
        if key not in NET_FWD["ports"]:
            NET_FWD["ports"].update(qemu_monitor.hostfwd_ports(NET_FWD["monitor"]))
        return NET_FWD["ports"][key]
    except Exception as e:  # (the monitor unreachable or silent, or no such forward)
        HOST_NET.append(f"##HOSTNET forwarded_port {proto}/{guest_port} FAIL: {type(e).__name__}: {e}")
        return 0


def remove_socket_dirs(*paths):
    """Remove the private directories `qemu_monitor.socket_path` made for these sockets."""
    for p in paths:
        if p:
            shutil.rmtree(os.path.dirname(p), ignore_errors=True)


NET_PCAP = os.environ.get("OS_NET_PCAP")


LOSSY_PROCS = []
LOSSY_SOCKETS = []

# the tests that run in lossy mode (the guest's suite runs only these when the kernel line says `net=lossy`)
LOSSY_REQUIRED = ["a_clean_end_is_never_taken_for_a_reset", "net_fetch_from_a_host_server", "net_httpd_for_the_host", "net_tcp_echo_for_the_host"]


def lossy_start(udp_port, tcp_port):
    """S9-SPEC 3.1: slirp lives in a second QEMU with no machine; the lossy relay sits between it and the guest's QEMU.
    OS_NET_LOSSY is the seed; OS_NET_LOSS, OS_NET_DUP, OS_NET_REORDER (fractions) and OS_NET_DELAY (ms) shape the link.
    The three are joined by unix sockets of their own (stream netdevs, the socket netdev's framing). Returns the guest's -netdev value."""
    slirp_path, relay_path = qemu_monitor.socket_path("slirp"), qemu_monitor.socket_path("relay")
    qemu = ["qemu-system-riscv64", "-machine", "none", "-nographic", "-nodefaults", *qemu_monitor.monitor_args(NET_FWD["monitor"]),
            "-serial", "none",
            "-netdev", f"user,id=u0,net=10.0.2.0/24,host=10.0.2.2,dhcpstart=10.0.2.15,hostfwd=udp:127.0.0.1:{udp_port}-:7777,hostfwd=tcp:127.0.0.1:{tcp_port}-:7778",
            "-netdev", "hubport,id=h0,hubid=0,netdev=u0",
            "-netdev", f"stream,id=s0,server=on,addr.type=unix,addr.path={slirp_path}",
            "-netdev", "hubport,id=h1,hubid=0,netdev=s0"]
    LOSSY_PROCS.append(subprocess.Popen(qemu, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
    env = os.environ
    relay = [sys.executable, os.path.join(os.path.dirname(os.path.abspath(__file__)), "net_lossy_relay.py"),
             "--listen", relay_path, "--slirp", slirp_path, "--seed", env["OS_NET_LOSSY"],
             "--loss", env.get("OS_NET_LOSS", "0.02"), "--dup", env.get("OS_NET_DUP", "0.01"),
             "--reorder", env.get("OS_NET_REORDER", "0.05"), "--delay", env.get("OS_NET_DELAY", "5")]
    LOSSY_PROCS.append(subprocess.Popen(relay, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE))
    LOSSY_SOCKETS.extend([slirp_path, relay_path])
    # (the relay connects to slirp's socket, waiting for it, and makes its own listening socket appear whole, renaming it into
    # place once it listens: once the path exists the guest's QEMU can connect)
    end = time.monotonic() + 15
    while not os.path.exists(relay_path):
        dead = [p for p in LOSSY_PROCS if p.poll() is not None]
        if dead or time.monotonic() > end:
            slirp_q, relay_p = LOSSY_PROCS[-2], LOSSY_PROCS[-1]
            slirp_status = slirp_q.poll()
            relay_p.kill()
            try:
                _, relay_err = relay_p.communicate(timeout=5)
            except Exception:
                relay_err = b""
            lossy_stop()
            raise SystemExit(f"the lossy relay never listened (slirp QEMU exit status {slirp_status}, relay exit status "
                             f"{relay_p.returncode}): {(relay_err or b'').decode(errors='replace').strip()}")
        time.sleep(0.05)
    return f"stream,id=n0,server=off,addr.type=unix,addr.path={relay_path}"


def lossy_stop():
    stats = ""
    remove_socket_dirs(*LOSSY_SOCKETS)
    LOSSY_SOCKETS.clear()
    for p in LOSSY_PROCS:
        p.terminate()
        try:
            _, err = p.communicate(timeout=5)
            if err and b"lossy relay" in err:
                stats = err.decode().strip()
        except Exception:
            p.kill()
    LOSSY_PROCS.clear()
    if stats:
        print(stats)


def net_args():
    # (0: slirp binds the forward on a port of the kernel's choosing, read back by `forwarded_port`)
    port = int(os.environ.get("OS_NET_HOSTPORT") or 0)
    if os.environ.get("OS_NET_PCAP"):
        pcap = os.environ["OS_NET_PCAP"]
    else:
        fd, pcap = tempfile.mkstemp(prefix=f"os-net-{os.getpid()}-", suffix=".pcap")
        os.close(fd)
    # the TCP forward is ready for S9 (guest port 7778; nothing listens there in S8, so a connect would be reset)
    tcp_port = int(os.environ.get("OS_NET_TCP_HOSTPORT") or 0)
    NET_FWD["ports"] = {}
    NET_FWD["monitor"] = qemu_monitor.socket_path("monitor")
    os.environ["OS_NET_PCAP_USED"] = pcap
    user = f"user,id=n0,net=10.0.2.0/24,host=10.0.2.2,dhcpstart=10.0.2.15,hostfwd=udp:127.0.0.1:{port}-:7777,hostfwd=tcp:127.0.0.1:{tcp_port}-:7778"
    if os.environ.get("OS_NET_LOSSY"):
        netdev = lossy_start(port, tcp_port)
    else:
        netdev = user
    # (IOMMU11: the device on `n0` is the PCI network function at 00:07.0, `pci_devices`; the random service seeds from the PCI
    # entropy function at 00:04.0, with QEMU's default backend)
    return [
        "-netdev", netdev,
        "-object", f"filter-dump,id=f0,netdev=n0,file={pcap}",
        # (the monitor of the QEMU that runs slirp, for `forwarded_port`; in lossy mode that is the slirp QEMU's own)
        *([] if os.environ.get("OS_NET_LOSSY") else qemu_monitor.monitor_args(NET_FWD["monitor"])),
    ]


LAST_RECORD = [None]


def rr_args():
    """The QEMU arguments of record/replay mode (KT2), or []. Recording needs no network device (it would need a network replay
    filter): run it with OS_SHARD=k (or OS_SHARD=a, OS_NET=0). The PCI disks go through QEMU's `blkreplay` filter (`pci_args`). Record mode runs the harts in one TCG thread (deterministic), so a race
    that needs true parallel harts may not reproduce under it (TESTING.md)."""
    rec, rep = os.environ.get("OS_RECORD"), os.environ.get("OS_REPLAY")
    if not rec and not rep:
        return []
    if os.environ.get("OS_NET") != "0":
        sys.exit("OS_RECORD / OS_REPLAY need a boot with no network: OS_SHARD=k (or OS_SHARD=a, OS_NET=0)")
    shift = "shift=auto"
    if rep:
        LAST_RECORD[0] = None
        return ["-icount", f"{shift},rr=replay,rrfile={rep}", *(["-s", "-S"] if os.environ.get("OS_GDB") == "1" else [])]
    os.makedirs(rec, exist_ok=True)
    LAST_RECORD[0] = os.path.join(rec, f"boot-{os.getpid()}-{int(time.time())}.rr")
    return ["-icount", f"{shift},rr=record,rrfile={LAST_RECORD[0]}"]


def elf_load_address(kernel: str) -> int:
    """The physical address the kernel ELF asks to be loaded at: `p_paddr` of its first PT_LOAD segment. The kernel is told this (`load=`
    on its line) and must find itself there (PL4c); a build that ignores the address it was meant for (an earlier version of the
    load-address test did) is caught because this is read from the ELF, not from what the build was asked for."""
    import struct
    with open(kernel, "rb") as f:
        head = f.read(64)
        phoff, = struct.unpack_from("<Q", head, 0x20)
        phentsize, phnum = struct.unpack_from("<HH", head, 0x36)
        for i in range(phnum):
            f.seek(phoff + i * phentsize)
            ph = f.read(phentsize)
            ptype, = struct.unpack_from("<I", ph, 0)
            if ptype == 1:
                paddr, = struct.unpack_from("<Q", ph, 24)
                return paddr
    raise SystemExit(f"{kernel}: no PT_LOAD segment")


def census_on() -> bool:
    """LA1 (OD326): a boot that runs user code has the lock census on (`census=on` on the kernel line: every lock take counted by class and by path, the table
    printed as `LOCKCENSUS` lines on the way to the exit device). Not a boot that measures: `OS_BENCH_FULL` (the instruction counts) and `OS_BENCH`, whose numbers
    stay clean; `OS_CENSUS=0` turns it off for a local run."""
    return os.environ.get("OS_CENSUS") != "0" and os.environ.get("OS_BENCH_FULL") != "1" and not os.environ.get("OS_BENCH")


def keep_census(text: str, label: str) -> list:
    """The `LOCKCENSUS` lines of a boot's output: appended to the file `OS_CENSUS_OUT` names when it is set (CI keeps it as an artifact, one per job), and
    checked to end: a census that was on and never printed its last line means the run did not reach the exit device."""
    lines = [l for l in text.split("\n") if l.startswith("LOCKCENSUS ")]
    out = os.environ.get("OS_CENSUS_OUT")
    if out and lines:
        with open(out, "a") as f:
            f.write(f"# boot: {label} shard={SHARD or '-'} harts={os.environ.get('OS_SMP', '1')}\n")
            f.write("\n".join(lines) + "\n")
    problems_found = []
    # (the census check is the only judge of which locks a path takes, so a boot may not pass without it: a test that says it was off, or a census
    # test that passed on a boot that printed no census, fails the boot)
    if census_on() and "skipped, the census is off" in text:
        problems_found.append("the census is on on the kernel line but the kernel says it is off")
    if census_on() and not lines and re.search(r"##TEST \w*(?:census|no_global_lock)\w* PASS", text):
        problems_found.append("the census is on and its tests ran, but the boot printed no census line: nothing was checked")
    if census_on() and lines:
        m = re.fullmatch(r"LOCKCENSUS end lines=(\d+)", lines[-1])
        if not m:
            problems_found.append("the lock census was cut short: its last line is not 'LOCKCENSUS end lines=<n>'")
        elif int(m[1]) != len(lines) - 1:
            problems_found.append(f"the lock census lost or garbled lines: it says {m[1]}, {len(lines) - 1} came through")
    if census_on() and lines and not problems_found:
        # LA2 (OD326 (3)): every take of a covered class is on a path `docs/reference/LOCK-ALLOW.md` names (the epic gate's boots and `make epic-bisect` all come here)
        import lock_census
        problems_found += lock_census.problems("\n".join(lines), label)
    return problems_found


def run(kernel: str, extra=()):
    """Boot `kernel`; return (lines, exit status, timed out)."""
    # (first, before anything reads the kernel: the parts of the command line a caller or the environment chooses)
    refused_devices.refuse([os.environ.get("OS_MACHINE", ""), os.environ.get("OS_BOOT_ARGS", ""), *extra])
    if os.environ.get("OS_LOAD") and int(os.environ["OS_LOAD"], 16) != elf_load_address(kernel):
        raise SystemExit(f"{kernel} is linked to load at {elf_load_address(kernel):#x}, not at OS_LOAD={os.environ['OS_LOAD']}: the load-address build did not take")
    # OD183: a boot whose harts, with those of the boots already running here, would exceed the host's cores is refused before
    # anything starts (the disks, the fixtures, the lossy relay); `host_cores.spawn` decides again, under its lock, as QEMU starts
    host_cores.check(planned_qemu(), warn=False)
    HOST_NET.clear()
    # T195: the servers the guest connects to, on ports the host chose for this boot (two boots on one host no longer collide); the
    # kernel line tells the guest where (`hostports=`)
    fixtures = host_fixtures.Fixtures(HOST_NET.append) if net_on() else None
    try:
        return run_with(kernel, extra, fixtures)
    finally:
        if fixtures:
            fixtures.close()


def planned_qemu():
    """The words of the boot's command line that say how many host threads it needs (`host_cores.threads_of`), from the environment,
    before the full command is built."""
    single = bool(os.environ.get("OS_ICOUNT") or os.environ.get("OS_RECORD") or os.environ.get("OS_REPLAY"))
    return ["qemu-system-riscv64", *(["-smp", os.environ["OS_SMP"]] if os.environ.get("OS_SMP") else []),
            *(["-icount", "auto"] if single else [])]


def oversubscribed_note():
    """The lines for a failed boot that ran overcommitted (T266, 2026-11-28; OD183): more harts in flight than the host has cores,
    which only `OS_ALLOW_OVERCOMMIT=1` lets start. The big kernel lock is a FIFO ticket lock, so each hand-over waits until the host
    runs the hart whose turn it is, and lock-heavy tests slow by a thousand times (the exclusion test 116 ms -> 139 s,
    `smp_churn_stress` seconds -> 20 minutes, measured at eight harts beside sixteen CPU hogs on ten cores)."""
    return [f"note: {w}" for w in host_cores.WARNINGS]


# A stall is diagnosed, not only reported (TESTING.md rule 11): the guest's QEMU has a monitor on a private unix socket, and a boot that stalls has the harts asked
# for where they are (`info registers -a`: the mode and program counter of each) before QEMU is killed. A hang with every hart in the firmware's idle or the kernel's `wfi` is a
# thread that waits for a wake that never came; one with a hart running is a loop. The monitor is off for the boots that record or replay (`-icount` runs one hart).
GUEST_MONITOR = [None]


def guest_monitor_args():
    """The `-monitor` arguments of the guest's QEMU: a private socket, or none."""
    if os.environ.get("OS_RECORD") or os.environ.get("OS_REPLAY"):
        return ["-monitor", "none"]
    GUEST_MONITOR[0] = qemu_monitor.socket_path("guest")
    return qemu_monitor.monitor_args(GUEST_MONITOR[0])


def stall_diagnosis():
    """What the monitor says about the harts of a stalled guest (empty if it cannot be asked): each hart's privilege mode, program counter, `satp`
    and integer registers (a hart in M-mode is in the firmware's idle: a halted one), and for each hart found in U-mode the instructions around its
    program counter and the words at its stack pointer, read through that hart's own page tables. A program that loops with no system call shows in
    nothing else: no line is printed, the kernel's stall dump needs a hart that passes its idle loop, and programs are placed at random, so a bare address names no
    function (the code and the stack do)."""
    if not GUEST_MONITOR[0]:
        return ""

    def ask(command):
        return qemu_monitor.monitor_command(GUEST_MONITOR[0], command, wait=3.0).split("\n")

    # (three looks, half a second apart: a hart that is at the same pc each time is parked or spins in one place, one that moves is running)
    out = ""
    for n in range(3):
        try:
            # (stopped while it is read: a running hart's `pc` is stale under TCG, which writes it only where one translated block does not jump
            # straight into the next; a stop brings the harts out of their blocks)
            ask("stop")
            try:
                text = ask("info registers -a")
            except Exception:
                try:
                    ask("cont")  # (a boot that goes on after a peek must not be left stopped)
                except Exception:
                    pass
                raise
        except Exception as e:  # (the monitor unreachable or silent)
            return out + f"\n  (the harts could not be asked: {e})"
        keep = [l.strip() for l in text if re.match(r"^\s*(CPU#\d+|priv\b|pc\b|satp\b)", l) or re.match(r"^\s*x\d+/", l)]
        out += f"\n  look {n + 1}:" + "".join("\n  " + kernel_names(l) for l in keep)
        if n == 0:
            out += user_hart_diagnosis(keep, ask)
        try:
            ask("cont")
        except Exception as e:
            return out + f"\n  (the guest could not be continued: {e})"
        if n < 2:
            time.sleep(0.5)
    return out


def user_hart_diagnosis(registers, ask):
    """For each hart of `registers` (the kept lines of `info registers -a`) in U-mode: the code around its pc and its stack (`stall_diagnosis`)."""
    harts, hart = {}, None
    for line in registers:
        if line.startswith("CPU#"):
            hart = int(line[4:])
            harts[hart] = {}
        elif hart is not None:
            harts[hart].update(re.findall(r"(priv|pc|x2/sp)\s+([0-9a-zA-Z]+)", line))
    out = ""
    for hart, r in harts.items():
        if r.get("priv") != "U" or "pc" not in r or "x2/sp" not in r:
            continue
        try:
            ask(f"cpu {hart}")
            # (from 128 bytes before: compressed instructions make the first few lines of a disassembly from a guess unreliable)
            code = ask(f"x /96i 0x{int(r['pc'], 16) - 128:x}")
            stack = ask(f"x /96gx 0x{int(r['x2/sp'], 16):x}")
        except Exception as e:
            return out + f"\n  (hart {hart}'s memory could not be read: {e})"
        out += f"\n  hart {hart} code:" + "".join("\n  " + l.strip() for l in code[1:] if l.strip())
        out += f"\n  hart {hart} stack:" + "".join("\n  " + l.strip() for l in stack[1:] if l.strip())
    return out


def run_with(kernel, extra, fixtures):
    cmd = [
        "qemu-system-riscv64", "-machine", os.environ.get("OS_MACHINE", DEFAULT_MACHINE), "-bios", "default",
        "-m", os.environ.get("OS_RAM", DEFAULT_RAM), "-display", "none", "-serial", "stdio", *guest_monitor_args(),
        # The clock (FS-SPEC section 7, step C1): the RTC starts from a known date and follows the virtual clock, so the test can
        # tell the time it is given from a made-up one.
        "-rtc", "base=2030-06-15T12:00:00,clock=vm",
        # HD1: `OS_DTB=<file>` boots with that device tree (`scripts/entropy_boot_test.py` strips the seeds from QEMU's own)
        *(["-dtb", os.environ["OS_DTB"]] if os.environ.get("OS_DTB") else []),
        "-cpu", os.environ.get("OS_CPU", "rva23s64"),  # PL1: the profile CPU is the only test CPU (only the negative control overrides it)
        # Harts (S5): the kernel must start and use all of them; OS_SMP=4 runs the whole suite on 4
        *(["-smp", os.environ["OS_SMP"]] if os.environ.get("OS_SMP") else []),
        # IOMMU5, IOMMU8, IOMMU9: the platform IOMMU is on the machine (`iommu-sys=on` in DEFAULT_MACHINE) and the functions of
        # PCI_DEVICES sit behind it (`iommu_platform=on`: their DMA and their MSI-X messages go through the IOMMU): the entropy function
        # at 00:04.0, which the suite's `iommu_*`, `iodomain_*` and `msi_*` tests program by hand, the block functions at 00:05.0 and
        # 00:06.0, which the `pci_*` tests drive (by hand, and through `devmgr`'s claim), and the network function at 00:07.0; the
        # hostile-driver matrix drives the entropy function and the scratch disk by hand. `devmgr` enumerates them all.
        *pci_args(),
        # Deterministic guest time (instruction counting): the tests then do not depend on how fast
        # the host is (work item T21). e.g. OS_ICOUNT=shift=4,sleep=off OS_DISK=0
        *(["-icount", os.environ["OS_ICOUNT"]] if os.environ.get("OS_ICOUNT") and not rr_args() else []),
        # Record and replay (KT2, TESTING.md): `OS_RECORD=<dir>` boots under QEMU's record mode and the harness keeps the recording only
        # when the boot fails; `OS_REPLAY=<file>` replays one (add OS_GDB=1 to wait for gdb on :1234 first)
        *rr_args(),
        # (no virtio-mmio device: since IOMMU12 the kernel admits none, as their DMA is outside the IOMMU; every disk, the network and
        # the entropy source are PCI functions, `pci_args`. The wired-interrupt tests use the RTC.)
        *(["-append", " ".join(a for a in ("bench=full" if os.environ.get("OS_BENCH_FULL") == "1" else "",
                                           "net=lossy" if os.environ.get("OS_NET_LOSSY") else "",
                                           "stalldump",  # (a hang prints what waits for what, after 30 s of silence with every hart idle, 90 s otherwise: `kernel/src/stalldiag.rs`)
                                           f"shard={SHARD}" if SHARD else "",
                                           "kfast" if SHARD == "k" and KFAST else "",
                                           f"kpart={KPART}" if KPART else "",
                                           f"kslice={SLICE[0]}/{SLICE[1]}" if SLICE else "",
                                           "census=on" if census_on() else "",  # (LA1: every lock take counted by class and path, printed at the end; see `census_on`)
                                           f"ram={os.environ.get('OS_RAM', DEFAULT_RAM)}",
                                           f"load={elf_load_address(kernel):#x}",
                                           os.environ.get("OS_BOOT_ARGS", ""),
                                           fixtures.boot_arg() if fixtures else "",
                                           host_stall.boot_arg(),
                                           # (T21, T284: guest time is the instruction count, so a timing test may hold a bound of the guest's own)
                                           "guesttime" if icount_sleep_off() and not rr_args() and os.environ.get("OS_SMP", "1") == "1" else "",
                                           f"chaos={os.environ['OS_CHAOS_SEED']}" if os.environ.get("OS_CHAOS_SEED") else "",
                                           f"chaospoints={os.environ['OS_CHAOS_POINTS']}" if os.environ.get("OS_CHAOS_POINTS") else "") if a)]
          ),
        # The network (S8, NET-SPEC 3.1): one virtio-net device on QEMU's user-mode network, with the addresses set
        # explicitly so no test depends on a default, a host-forwarded UDP port to the guest's 7777, and a packet
        # capture of everything the guest and slirp exchange. OS_NET=0 leaves it off; OS_NET_PCAP names the capture;
        # OS_NET_HOSTPORT names the forwarded host port (otherwise slirp binds one of its choosing, `forwarded_port`).
        *(net_args() if net_on() else []),
        *extra, "-kernel", kernel,
    ]
    refused_devices.refuse(cmd)
    try:
        if os.environ.get("OS_PROFILE"):
            out, status, timed_out = run_profiled(cmd, kernel)
        else:
            out, status, timed_out = run_streaming(cmd)
    finally:
        lossy_stop()  # (also when the boot was refused: OD183)
        if net_on():
            remove_socket_dirs(NET_FWD["monitor"])
        remove_socket_dirs(GUEST_MONITOR[0])
        GUEST_MONITOR[0] = None
    text = out.decode("utf-8", errors="replace").replace("\r\n", "\n")
    # (the kernel's `##` lines, and `devmgr`'s, which reach the console behind the kernel's `user: ` prefix: DEVMGR_PCI)
    return [l for l in text.split("\n") if l.startswith("##") or l.startswith(("user: ## devmgr: ", "user: ##TRACE ", "user: ##LOAD ")) or l.startswith("latency: window:")], status, timed_out, text


def parse(lines):
    """-> (boot, tests, done, panics, malformed): tests is a list of (name, ok, detail)."""
    boot, tests, done, panics, bad = None, [], None, [], []
    LAST_BENCH.clear()
    LAST_FF.clear()
    LAST_IOMMU_FAULTS.clear()
    LAST_IOMMU_FENCES.clear()
    LAST_DEVMGR_PCI.clear()
    LAST_DEVMGR_TEST.clear()
    LAST_HOSTSTALLS.clear()
    untested = 0  # (the first of LAST_DEVMGR_PCI that no `##TEST` line has followed)
    for line in lines:
        if line.startswith("##FF "):
            LAST_FF.append(line)
        elif m := IOMMU_FAULT.match(line):
            LAST_IOMMU_FAULTS.append((int(m[1]), m[2], int(m[3], 16), m[4]))
        elif m := IOMMU_FENCE.match(line):
            LAST_IOMMU_FENCES.append(m[1])
        elif m := DEVMGR_PCI.match(line):
            LAST_DEVMGR_PCI.append(m.groups())
        elif m := BOOT.match(line):
            boot = m.groups()
        elif m := TEST.match(line):
            tests.append((m[1], m[2] == "PASS", m[3] or ""))
            LAST_DEVMGR_TEST.update({i: m[1] for i in range(untested, len(LAST_DEVMGR_PCI))})
            untested = len(LAST_DEVMGR_PCI)
        elif m := DONE.match(line):
            done = (int(m[1]), int(m[2]))
        elif m := BENCH.match(line):
            LAST_BENCH.append(m.groups())
        elif line.startswith("##PANIC "):
            panics.append(line[8:])
        elif line.startswith(("##TRACE ", "user: ##TRACE ")):
            pass  # (checked by `trace_problems` for the program that panics on purpose)
        elif line.startswith("user: ##LOAD "):
            pass  # (DL1: the loader's line for a load that failed; `trace_problems` wants one of each test that fails a load on purpose)
        elif HOSTSTALL.match(line):
            LAST_HOSTSTALLS.append(float(HOSTSTALL.match(line)[2]))
        elif line.startswith("##LATEIRQ late-irq: "):
            pass  # (T284: what a late timer interrupt interrupted; a diagnostic, never a verdict)
        elif PAUSE.match(line):
            pass  # (T284: a window of a timing test that a pause of the host covered, re-sampled; it stays in the serial log)
        elif line.startswith("##SCHED "):
            pass  # (T243: the scheduler report a failing test asks for with `debug_stat(132)`; it stays in the serial log)
        elif SLOW.match(line):
            pass  # (T287: printed as a note when the boot passes, below; it stays in the serial log)
        elif line.startswith("latency: window:"):
            pass  # (counted by `problems`)
        else:
            bad.append(line)
    return boot, tests, done, panics, bad


def problems(lines, status, timed_out, expect_fail: bool, required=None):
    boot, tests, done, panics, bad = parse(lines)
    found = []
    if timed_out:
        found.append(TIMEOUT_REASON[0])
    if boot is None:
        found.append("no ##BOOT line")
    if bad:
        found.append(f"malformed ## lines: {bad}")
    if os.environ.get("OS_HOST_STALL"):
        # (T284) the injector must have stalled the emulator, and the guest must have seen a stall land (its own self-test, which runs
        # only when the kernel line says `hoststall=`, and only in a test kernel: the injector is for test kernels)
        if not LAST_HOSTSTALLS:
            found.append("OS_HOST_STALL is set but the injector made no stall (no ##HOSTSTALL line)")
        if HOST_STALL_TEST not in {n for n, _, _ in tests}:
            found.append(f"OS_HOST_STALL is set but the guest did not report {HOST_STALL_TEST}")
    elif LAST_HOSTSTALLS:
        found.append("##HOSTSTALL lines in a boot without OS_HOST_STALL")
    if "ff=" in os.environ.get("OS_BOOT_ARGS", ""):
        # (T189) the run asked for counters near their end: the kernel must say it understood, and every name and value
        if not LAST_FF:
            found.append("the boot arguments carry ff= but the kernel reported no ##FF line (the counters did not start where the run asked)")
        elif any(" error " in l for l in LAST_FF):
            found.append(f"ff= was not understood: {LAST_FF}")
    found += trace_problems(lines, tests)
    if panics:
        found.append(f"panic: {panics}")
    if LAST_IOMMU_FENCES:
        # (IOMMU-SPEC 6.4, IO8) a fence that did not complete leaks what it would have released: never part of a passing run
        found.append(f"IOMMU fence timeouts: {LAST_IOMMU_FENCES}")
    if not tests:
        found.append("no ##TEST lines")
    if done is None:
        found.append("no ##DONE line")
    else:
        passed = sum(1 for _, ok, _ in tests if ok)
        failed = len(tests) - passed
        if done != (passed, failed):
            found.append(f"##DONE {done} disagrees with the lines ({passed} pass, {failed} fail)")
        if expect_fail and failed != 1:
            found.append(f"expected exactly one failing test, saw {failed}")
        if not expect_fail and failed:
            found.append(f"failing tests: {[n for n, ok, _ in tests if not ok]}")
    missing = [n for n in shard_required(required) if n not in {n for n, _, _ in tests}]
    if SHARD == "a" and any(is_shard_b_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard b")
    if SHARD == "a" and any(is_shard_c_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard c")
    if SHARD == "a" and any(is_shard_d_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard d")
    if SHARD == "a" and any(is_shard_f_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard f")
    if SHARD == "a" and any(is_shard_g_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard g")
    if SHARD == "a" and any(is_shard_h_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard h")
    if SHARD == "a" and any(is_shard_i_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard i")
    if SHARD == "a" and any(is_shard_j_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard j")
    if SHARD == "a" and any(is_shard_m_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard m")
    if SHARD == "m" and any(n in SUITE_TESTS and not is_shard_m_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard m ran tests of the suite that do not belong to it")
    if SHARD == "a" and any(is_shard_l_test(n) for n, _, _ in tests):
        found.append("shard a ran tests that belong to shard l")
    if SHARD == "i" and any(n in SUITE_TESTS and not is_shard_i_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard i ran tests of the suite that do not belong to it")
    if SHARD == "j" and any(n in SUITE_TESTS and not is_shard_j_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard j ran tests of the suite that do not belong to it")
    if SHARD == "l" and any(n in SUITE_TESTS and not is_shard_l_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard l ran tests of the suite that do not belong to it")
    if SHARD == "g" and any(n in SUITE_TESTS and not is_shard_g_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard g ran tests of the suite that do not belong to it")
    if SHARD == "h" and any(n in SUITE_TESTS and not is_shard_h_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard h ran tests of the suite that do not belong to it")
    if SHARD == "f" and any(n in SUITE_TESTS and not is_shard_f_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard f ran tests of the suite that do not belong to it")
    if SHARD == "c" and any(n in SUITE_TESTS and not is_shard_c_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard c ran tests of the suite that do not belong to it")
    if SHARD == "d" and any(n in SUITE_TESTS and not is_shard_d_test(n) and n != SHARD_C_PREREQ for n, _, _ in tests):
        found.append("shard d ran tests of the suite that do not belong to it")
    if SHARD == "k" and KFAST and any(n in SLOW_TESTS for n, _, _ in tests):
        found.append("a kfast boot ran tests marked slow")
    if SHARD == "x" and any(n in SUITE_TESTS and n != EXHAUST_TEST for n, _, _ in tests):
        found.append(f"the exhaustion boot ran other tests of the suite: {[n for n, _, _ in tests if n in SUITE_TESTS and n != EXHAUST_TEST]}")
    if SHARD != "x" and any(n == EXHAUST_TEST for n, _, _ in tests):
        found.append(f"{EXHAUST_TEST} ran outside the exhaustion boot")
    if SHARD == "e" and any(n in SUITE_TESTS and n not in END_OF_RANGE_TESTS for n, _, _ in tests):
        found.append(f"the end-of-range boot ran other tests of the suite: {[n for n, _, _ in tests if n in SUITE_TESTS and n not in END_OF_RANGE_TESTS]}")
    if SHARD == "e" and "ff=" not in os.environ.get("OS_BOOT_ARGS", ""):
        found.append("the end-of-range boot has no ff= on its kernel line: its counters start at zero")
    if SHARD != "e" and any(n in ("counters_refuse_at_their_end", "counters_stop_at_the_end") for n, _, _ in tests):
        found.append("the end-of-range tests ran outside the end-of-range boot")
    if KPART == "rest" and any(n in BIG_SECOND_HALF for n, _, _ in tests):
        found.append(f"the first half of the 4 GiB boot ran a test of the second: {[n for n, _, _ in tests if n in BIG_SECOND_HALF]}")
    # (the 4 GiB latency test asserts on a figure only the `latency-trace` kernel has: it must have printed its window at the start and after each of its
    # four operations, or the bound was checked against 0)
    latency_test = "a_two_gib_vmo_committed_whole_stays_within_the_latency_bound"
    if (KPART == "rest" and os.environ.get("OS_RAM") == "4G" and any(n == latency_test and ok for n, ok, _ in tests)
            and sum(l.startswith("latency: window:") for l in lines) < 5):
        found.append("the 4 GiB boot printed fewer than 5 `latency: window:` lines: the latency bound was not measured")
    if KPART == "threads" and any(n in SUITE_TESTS and n not in BIG_SECOND_HALF and n != SWAP_PREREQ for n, _, _ in tests):
        found.append(f"the second half of the 4 GiB boot ran other tests of the suite: {[n for n, _, _ in tests if n in SUITE_TESTS and n not in BIG_SECOND_HALF and n != SWAP_PREREQ]}")
    if KPART == "noswap" and any(n in SWAP_HEAVY + LIFECYCLE_HEAVY for n, _, _ in tests):
        found.append(f"the first half of the four-hart boot ran a test of the second: {[n for n, _, _ in tests if n in SWAP_HEAVY + LIFECYCLE_HEAVY]}")
    if KPART == "swap" and any(n in SUITE_TESTS and n not in SWAP_HEAVY + LIFECYCLE_HEAVY + SWAP_HALF_ONLY and n != SWAP_PREREQ for n, _, _ in tests):
        found.append(f"the swap half of the four-hart boot ran other tests of the suite: {[n for n, _, _ in tests if n in SUITE_TESTS and n not in SWAP_HEAVY + LIFECYCLE_HEAVY + SWAP_HALF_ONLY and n != SWAP_PREREQ]}")
    if KPART != "swap" and any(n in SWAP_HALF_ONLY for n, _, _ in tests):
        found.append(f"a boot other than the swap half of the four-hart boot ran {SWAP_HALF_ONLY}")
    if SLICE and any(n in SUITE_TESTS and not in_slice(n) for n, _, _ in tests):
        found.append(f"a slice {SLICE[0]}/{SLICE[1]} boot ran tests of another slice: {[n for n, _, _ in tests if n in SUITE_TESTS and not in_slice(n)]}")
    if SHARD == "k" and any(is_system_test(n) for n, _, _ in tests):
        found.append(f"a kernel-only boot ran System tests: {[n for n, _, _ in tests if is_system_test(n)]}")
    found += fresh_machine_problems([n for n, _, _ in tests])
    if missing:
        found.append(f"required tests not reported: {missing}")
    if len({n for n, _, _ in tests}) != len(tests):
        found.append("duplicate test names")
    if not timed_out:
        if expect_fail and status == 0:
            found.append("a failing run exited with status 0")
        if not expect_fail and status != 0:
            found.append(f"exit status {status}, expected 0")
    return found


def round_robin_run(kernel):
    generic = [n for n in REQUIRED if n not in PRIORITY_ONLY and n != "scheduler_class_is_fixed_priority"]
    generic.append("scheduler_class_is_round_robin")  # proves the feature really selected it
    return (kernel, False, generic, "round-robin class kernel (generic tests only)")


def negative_control(kernel, test):
    """A kernel built with a safety mechanism switched off (the `fault-*` features) must fail the
    test that guards the mechanism: by that test failing, or (when the missing mechanism crashes
    or hangs the kernel) by the run not completing. A clean run means the guard is vacuous."""
    STOP_ON_FAIL.clear()
    STOPPED.clear()
    STOP_ON_FAIL.update(test.split(","))
    lines, status, timed_out, text = run(kernel)
    found = problems(lines, status, timed_out, False)
    if STOPPED:
        # (the boot was stopped at the guarded test's FAIL line: the verdict below is that line's, and the rest was not run)
        print(f"negative control: the boot was stopped at the FAIL line of {STOPPED[0]}")
    if not found:
        print(f"negative control FAILED: {kernel} passed although it lacks the mechanism {test} guards",
              file=sys.stderr)
        return 1
    _, tests, _, panics, _ = parse(lines)
    failed = [n for n, ok, _ in tests if not ok]
    passed = [n for n, ok, _ in tests if ok]
    # (a control may name several tests, comma separated: those that end a process through the same mechanism; the first of them that fails or hangs is the detection)
    names = test.split(",")
    if len(names) > 1:
        hit = [n for n in names if n in failed]
        if hit:
            print(f"negative control passed: {hit[0]} failed without its mechanism ({kernel})")
            return 0
        order = [n for n in shard_required(None) if n not in {x for x, _, _ in tests}]
        if order and order[0] in names:
            print(f"negative control passed: {order[0]} crashed or hung the kernel without its mechanism ({kernel})")
            return 0
        test = names[-1]
    if test in passed:
        if timed_out or not any(l.startswith("##DONE") for l in lines):
            # a race: the guarded test got through this time, and the kernel without the mechanism then crashed or hung in the next test that tears a process
            # down (the normal kernel finishes the same suite, so the fault is what stopped it). The guard is not vacuous. (Soak, 2026-11-23: on a hosted runner
            # `teardown_with_threads_on_other_harts` passed and `kill_a_spinning_child` stalled.)
            print(f"negative control passed: {test} passed, but the run did not complete without its mechanism ({kernel}; {found[:1]})")
            return 0
        print(f"negative control FAILED: {test} passed without its mechanism ({found})", file=sys.stderr)
        return 1
    if test not in failed:
        # the kernel crashed or hung: it must have been inside the guarded test, i.e. the named
        # test is the first required test that was not reported (not an earlier, unrelated hang)
        order = [n for n in shard_required(None) if n not in {x for x, _, _ in tests}]
        if not order or order[0] != test:
            print(f"negative control FAILED: the run stopped before {test} (first missing: "
                  f"{order[:1]}), so the control never reached it", file=sys.stderr)
            return 1
    how = "failed" if test in failed else "crashed or hung the kernel"
    # (T284: `OS_NEG_DETAIL=<words>` requires the guarded test to have failed with those words, so a control is not passed by a failure
    # of another kind, such as "host pause" for the planted-delay kernel under the injector)
    want = os.environ.get("OS_NEG_DETAIL")
    if want and not any(n == test and not ok and want in d for n, ok, d in tests):
        print(f"negative control FAILED: {test} did not fail with {want!r} ({[d for n, ok, d in tests if n == test]})", file=sys.stderr)
        return 1
    # (the guarded test's own words, so a run by hand records how the control was caught: the round of a race, say; T283)
    said = next((d for n, ok, d in tests if n == test and not ok), "")
    print(f"negative control passed: {test} {how} without its mechanism ({kernel})" + (f": {said}" if said else ""))
    return 0


def expect_panic(kernel, needle):
    """A kernel built to fail in one specific way (the `stack-overflow-demo` feature) must stop with a
    `##PANIC` line containing `needle`, a nonzero exit status and no hang: the mechanism that reports the
    failure works (a kernel without it would pass its tests or hang silently)."""
    lines, status, timed_out, _ = run(kernel)
    _, _, _, panics, _ = parse(lines)
    if timed_out:
        print(f"expected panic FAILED: {kernel} hung instead of reporting {needle!r}", file=sys.stderr)
        return 1
    if not any(needle in p for p in panics) or status in (0, None):
        print(f"expected panic FAILED: no ##PANIC containing {needle!r} with a failing exit status "
              f"(panics {panics}, status {status})", file=sys.stderr)
        return 1
    print(f"expected panic seen: {needle!r} ({kernel})")
    return 0


def marker_problems(text, strict):
    """The markers of the tests that must have run their full path (not skipped), for the tests this boot runs (a kfast boot does not run `slow` ones)."""
    found = []
    # The interrupt-object test must have run its full path (the RTC's alarm, an interrupt), not skipped: every boot that runs it
    # (the Kernel tests and shard a; IOMMU12 moved it from the virtio-mmio disk to the RTC, which every machine here has).
    if (strict and SHARD != "b" and ran_in_boot("interrupt_object_fires_and_masks")
            and "s6: interrupt path exercised" not in text):
        found.append("the interrupt-object test did not reach the device interrupt")
    # The block-driver tests must have found the disk and run, with interrupts.
    if (strict and os.environ.get("OS_DISK") != "0" and ran_in_boot("blk_round_trip")
            and "s6: blkd exercised (interrupts)" not in text):
        found.append("the block-driver tests did not run with interrupts")
    # T286 (T44): where the boot has the fault disks, the driver's ReadOnly, IoError and Timeout were each seen (not skipped)
    if (strict and fault_disks_on() and ran_in_boot("blk_reports_read_only_io_errors_and_timeouts")
            and "s6: blkd reported ReadOnly, IoError and Timeout" not in text):
        found.append("the fault-disk test did not run to its end (no 's6: blkd reported ReadOnly, IoError and Timeout')")
    return found


def selftest_k() -> int:
    """The harness must fail a kernel-only boot that lacks a Kernel test or ran a System test (KT1 acceptance)."""
    global SHARD, SLICE
    SHARD = "k"
    need = shard_required(None)
    assert need and all(not is_system_test(n) for n in need), "the required list of a k boot holds a System test"
    def lines_for(names):
        names = [n for n in names if n in FRESH_MACHINE] + [n for n in names if n not in FRESH_MACHINE]  # (the suite runs the fresh-machine tests first)
        out = ["##BOOT kernel test"]
        out += [f"##TEST {n} PASS" for n in names]
        out.append(f"##DONE pass={len(names)} fail=0")
        return out
    # (the markers: a kfast boot skips the tests marked slow, so it must not ask for their markers; a boot that runs them must)
    global KFAST
    saved_kfast = KFAST
    try:
        fd = fault_disks_on()
        KFAST = False
        marker_whole = marker_problems("", True)
        KFAST = True
        marker_fast = marker_problems("", True)
    finally:
        KFAST = saved_kfast
    # (devmgr's claim lines: only the refusals for room that NO_ROOM_CLAIMS names are allowed, each in its own test)
    def claim_lines(function, what, test, n=1):
        parse([f"user: ## devmgr: pci {function} claim failed {what}"] * n + [f"##TEST {test} PASS"])
        return [f for f in devmgr_pci_problems() if "a claim of" in f]
    at = {ids: f"00:{slot:02x}.0" for slot, _, ids, _, _ in pci_devices()} if os.environ.get("OS_PCI_TEST") != "0" else {}
    net, rng = at.get(NET_PCI_IDS), at.get(RNG_PCI_IDS)
    netsup, daemons = NO_ROOM_CLAIMS
    claims = {} if net is None or rng is None else {
        "the provoked re-claim refusals are allowed": not claim_lines(net, "Domain (no room)", netsup, 3),
        "one more than they can be is reported": len(claim_lines(net, "Domain (no room)", netsup, 4)) == 1,
        "the sweeps' refusals are allowed": not claim_lines(net, "the BAR VMO (no room)", daemons, 40)
                                            and not claim_lines(rng, "the BAR VMO (no room)", daemons, 40),
        "a domain refused for another reason is reported": bool(claim_lines(net, "Domain", netsup)),
        "a BAR VMO refused for another reason is reported": bool(claim_lines(rng, "the BAR VMO", daemons)),
        "another step refused for room is reported": bool(claim_lines(rng, "Domain (no room)", daemons)),
        "another function's refusal is reported": bool(claim_lines(rng, "Domain (no room)", netsup)),
        "a refusal for room in another test is reported": bool(claim_lines(net, "the BAR VMO (no room)", "net_children_restart")),
    }
    results_marker = {
        "a boot that runs the fault-disk test asks for its marker": (not fd) or any("fault-disk" in f for f in marker_whole),
        "a kfast boot does not ask for the marker of a slow test": ("blk_reports_read_only_io_errors_and_timeouts" not in SLOW_TESTS
                                                                    or not any("fault-disk" in f for f in marker_fast)),
    }
    ok = problems(lines_for(need), 0, False, False)
    missing_case = problems(lines_for(need[1:]), 0, False, False)
    extra_case = problems(lines_for(need + ["memfsd_rename"]), 0, False, False)
    consumer = "the_object_cap_is_reached_without_a_kernel_panic"
    late = [n for n in need if n not in FRESH_MACHINE]
    late_case = problems(["##BOOT kernel test"] + [f"##TEST {n} PASS" for n in late[:late.index(consumer) + 1] + FRESH_MACHINE[:1] + late[late.index(consumer) + 1:]] + [f"##DONE pass={len(need)} fail=0"], 0, False, False)
    results = {"a fresh-machine test after a test that takes the machine down is reported": any("need a fresh machine" in f for f in late_case),
               "the fresh-machine tests are named and are tests of the suite": bool(FRESH_MACHINE) and all(n in SUITE_TESTS for n in FRESH_MACHINE),
               "a complete boot passes": not any("required" in f or "System" in f for f in ok),
               "a missing Kernel test is reported": any("required tests not reported" in f for f in missing_case),
               "a System test is reported": any("System tests" in f for f in extra_case)}
    # the slices of a kernel-only boot (`OS_KSLICE`): together they are the boot, and no test but the images' fetches is in two of them
    global SLICE
    whole = shard_required(None)
    for n in (2, 3, 4):
        seen = {}
        for i in range(n):
            SLICE = (i, n)
            for t in shard_required(None):
                seen.setdefault(t, []).append(i)
        SLICE = None
        results[f"the {n} slices together are the boot"] = set(seen) == set(whole)
        results[f"in {n} slices a test is in one, but the fetches in all"] = all(
            len(v) == (n if t.startswith("fetch_") and t in SUITE_TESTS else 1) for t, v in seen.items() if t in SUITE_TESTS)
    # (the suite's `slice_hash` gives these figures too: the two must agree for a slice to run the tests the harness expects of it)
    results["the hash is the suite's"] = (slice_hash("fetch_the_program_image"), slice_hash("a_swap_read_waits_for_a_frame_a_write_frees")) == (304218950, 2674045788)
    SLICE = (0, 2)
    other = next(t for t in whole if t in SUITE_TESTS and not in_slice(t))
    own = shard_required(None)
    slice_ok = problems(lines_for(own), 0, False, False)
    slice_extra = problems(lines_for(own + [other]), 0, False, False)
    SLICE = None
    results["a complete slice passes"] = not any("required" in f or "slice" in f for f in slice_ok)
    results["a test of another slice is reported"] = any("another slice" in f for f in slice_extra)
    # (the scratch disk's check follows the slice: a sector a test of another slice writes is zero, and one of this slice's tests is not allowed to leave zeros)
    last = 16 * 1024 * 2 - 1
    import tempfile
    def disk_with(patterned):
        pat = lambda s: bytes((s * 31 + i * 7 + 5) & 0xFF for i in range(512))
        img = bytearray(16 * 1024 * 2 * 512)
        img[0:512] = bytes((i * 7 + 3) & 0xFF for i in range(512))
        for sec in range(16 * 1024 * 2):
            o = disk_owner(sec, last)
            if o in patterned:
                img[sec * 512:(sec + 1) * 512] = pat(sec)
        img[5000 * 512:5016 * 512] = bytes(16 * 512)  # (zeros, or the in-flight write's data: either is allowed)
        # (the sectors no test of this list owns: the zero default or the fixed patterns of the other tests)
        for sec in range(8024, 8032):
            if "blk_round_trip" in patterned:
                img[sec * 512:(sec + 1) * 512] = bytes(((sec - 8024) * 512 + i) % 253 for i in range(512))
        for sec in range(8032, 8040):
            if "blk_round_trip" in patterned:
                img[sec * 512:(sec + 1) * 512] = bytes(((sec - 8032) * 512 + i) % 241 for i in range(512))
        if "blk_driver_killed_mid_write" in patterned:
            img[9200 * 512:9201 * 512] = bytes((i * 17 + 9) & 0xFF for i in range(512))
        f = tempfile.NamedTemporaryFile(delete=False)
        f.write(img)
        f.close()
        return f.name
    owners = [t for _, t in DISK_OWNERS]
    saved = SLICE
    try:
        SLICE = None
        every = disk_with(set(owners))
        results["a whole run's disk holds every test's sectors"] = check_disk(every) == []
        results["a whole run with a test's sectors zero fails"] = bool(check_disk(disk_with(set(owners) - {"blk_driver_killed_mid_write"})))
        ok_all = True
        bad_all = True
        for n in (2, 3):
            for i in range(n):
                SLICE = (i, n)
                mine = {t for t in owners if in_slice(t)}
                ok_all &= check_disk(disk_with(mine)) == []
                if mine != set(owners):
                    # a slice's disk with a test of another slice's sectors written is wrong: nothing of this run wrote them
                    bad_all &= bool(check_disk(disk_with(set(owners))))
                for t in mine - {"blk_driver_cannot_reach_outside"}:  # (its sector may be zero: the IOMMU may have refused the write)
                    bad_all &= bool(check_disk(disk_with(mine - {t})))
        results["in every slice the disk holds the sectors of its tests and zeros elsewhere"] = ok_all
        results["a slice that lacks a test's sectors, or has another's, fails"] = bad_all
    finally:
        SLICE = saved
    results.update(results_marker)
    results.update(claims)
    # (a negative control of one test ends at that test's FAIL line, so that what the mutant does to the tests after it cannot hang the job)
    global run
    real, armed = run, []
    def fake(_kernel):
        armed.append(set(STOP_ON_FAIL))
        return ["##TEST t FAIL planted", "##DONE pass=0 fail=1"], 1, False, ""
    try:
        run = fake
        with contextlib.redirect_stdout(io.StringIO()):
            one_test("kernel", "t", must_fail=True)
    finally:
        run = real
        STOP_ON_FAIL.clear()
    results["a negative control of one test is stopped at its FAIL line"] = armed == [{"t"}]
    results.update(selftest_one())
    for what, good in results.items():
        print(("ok: " if good else "FAIL: ") + what)
    return 0 if all(results.values()) else 1


def selftest_one() -> dict:
    """`--one` and `--one-fails` over made-up boots: every failure is named, however far above the tail it is, and only the named test's own
    FAIL catches a negative control."""
    global run
    filler = [f"##TEST k{i} PASS" for i in range(100)]
    def boot(*tests):
        lines = [*tests, *filler]
        fails = sum(" FAIL" in l for l in lines)
        return lines, 1 if fails else 0, False, ""
    def outcome(lines, must_fail, timed_out=False):
        out, err = io.StringIO(), io.StringIO()
        global run
        run = lambda _kernel: (*boot(*lines)[:2], timed_out, "")
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = one_test("kernel", "t", must_fail=must_fail, keep_log=False)
        return rc, out.getvalue() + err.getvalue()
    real, want = run, os.environ.pop("OS_REQUIRE_LINE", None)
    other, mine, ok = "##TEST other FAIL planted elsewhere", "##TEST t FAIL planted here", "##TEST t PASS"
    try:
        passed = outcome([other, ok, "##DONE pass=101 fail=1"], False)
        caught_not = outcome([other, ok, "##DONE pass=101 fail=1"], True)
        absent = outcome([other, "##DONE pass=100 fail=1"], True)
        caught = outcome([other, mine, "##DONE pass=100 fail=2"], True)
        clean = outcome([ok, "##DONE pass=101 fail=0"], False)
        failed = outcome([mine, "##DONE pass=100 fail=1"], False)
        hung = [outcome([other], m, timed_out=True) for m in (False, True)]
        panicked = [outcome(["##PANIC planted panic"], m) for m in (False, True)]
    finally:
        run = real
        STOP_ON_FAIL.clear()
        if want is not None:
            os.environ["OS_REQUIRE_LINE"] = want
    return {
        "--one fails on another test's failure and prints its line": passed[0] == 1 and other in passed[1] and "'other'" in passed[1],
        "a negative control is not caught by another test's failure": caught_not[0] == 1 and other in caught_not[1],
        "a negative control whose test never ran is not caught": absent[0] == 1 and other in absent[1],
        "a caught negative control names the other failures too": caught[0] == 0 and other in caught[1] and "also failed" in caught[1],
        "--one passes a clean boot": clean[0] == 0 and "FAIL" not in clean[1],
        "the named test's own FAIL line is printed, failing or caught": failed[0] == 1 and mine in failed[1] and mine in caught[1],
        "a boot that hung before the test is neither a pass nor a catch": all(rc == 1 for rc, _ in hung),
        "a panic before the test is neither a pass nor a catch, and is printed": all(rc == 1 and "##PANIC planted panic" in o for rc, o in panicked),
    }


def one_test(kernel, test, must_fail=False, keep_log=True):
    """One suite test alone (the kernel's suite built with OS_SUITE_ONLY=TEST, `scripts/netd_oom_boot.sh`): 0 when it ran, passed, and nothing
    else failed or panicked. Every `##TEST ... FAIL` line of the boot is printed, a named test's or not (the kernel's own tests run first),
    also when a negative control is caught: its verdict is by the named test's own FAIL line, and another test's failure never makes it. With `must_fail` (a negative control): 0 only when the test itself reported FAIL; a stall, a panic or a boot
    that never reached it is not a detection. The boot is stopped at that FAIL line: what a mutant does to the tests after it says nothing, and
    one that loses a wake would hang there. `test` may be several names with commas between them (a suite built with them all): each must have run."""
    STOP_ON_FAIL.clear()
    STOPPED.clear()
    if must_fail:
        STOP_ON_FAIL.update(test.split(","))
    lines, status, timed_out, text = run(kernel)
    _, tests, done, panics, _ = parse(lines)
    names = test.split(",")
    mine = [(ok, detail) for n, ok, detail in tests if n in names]
    # (WN4) a test that passes without the build feature it is for must say that it ran with it
    want = os.environ.get("OS_REQUIRE_LINE")
    if must_fail:
        good = len(mine) == 1 and not mine[0][0]
    else:
        ran = sorted(n for n, _, _ in tests if n in names)
        good = ran == sorted(names) and all(ok for ok, _ in mine) and done is not None and not timed_out and not panics and all(ok for _, ok, _ in tests)
        untraced = trace_problems(lines, tests)
        good = good and (not want or want in text) and not untraced
    # (whole, and first: a failure can be far above the last lines printed)
    failures = [(n, detail) for n, ok, detail in tests if not ok]
    others = [n for n, _ in failures if n not in names]
    for n, detail in failures:
        print(f"##TEST {n} FAIL {detail}".rstrip())
    if good:
        also = f"; also failed, not part of the verdict: {others}" if others else ""
        print(f"{test}: {'FAILED, as the negative control requires' if must_fail else 'PASS'} ({kernel}{also})")
        return 0
    for p in panics:
        print(f"##PANIC {p}")
    print("--- the last of the serial output ---")
    for l in lines[-60:]:
        print(l)
    what = "negative control not caught" if must_fail else "FAIL"
    summary = (f"{test}: {what} ({kernel}; ran {mine}, failing tests {[n for n, _ in failures]}, ##DONE {done}, status {status}, "
               f"timed out {timed_out}, panics {panics[:1]})")
    if not must_fail:
        missing = sorted(set(names) - {n for n, _, _ in tests})
        if missing:
            summary += f"\nnot reported: {missing}"
        summary += "".join(f"\n{p}" for p in trace_problems(lines, tests))
        if want and want not in text:
            summary += f"\nthe boot did not print the required line: {want!r}"
    if timed_out:
        summary += "\n" + TIMEOUT_REASON[0]
    try:
        if keep_log:
            os.makedirs("target/fail-logs", exist_ok=True)
            with open(f"target/fail-logs/one-{test[:100]}-{int(time.time())}.log", "w") as lf:
                lf.write(summary + "\n--- serial output ---\n" + text)
    except OSError:
        pass
    print(summary, file=sys.stderr)
    return 1


def main() -> int:
    if len(sys.argv) == 2 and sys.argv[1] == "--selftest-k":
        return selftest_k()
    # `--expect-panic NEEDLE KERNEL`: a kernel that must stop with a panic containing NEEDLE
    if len(sys.argv) == 4 and sys.argv[1] == "--expect-panic":
        return expect_panic(sys.argv[3], sys.argv[2])
    # `--one KERNEL TEST`: a suite built for one test, which must pass
    if len(sys.argv) == 4 and sys.argv[1] == "--one":
        return one_test(sys.argv[2], sys.argv[3])
    # `--one-fails KERNEL TEST`: the same suite against a mutant, where the test must report FAIL
    if len(sys.argv) == 4 and sys.argv[1] == "--one-fails":
        return one_test(sys.argv[2], sys.argv[3], must_fail=True)
    # `--neg KERNEL TEST`: a fault-injection kernel that must be caught
    if len(sys.argv) == 4 and sys.argv[1] == "--neg":
        return negative_control(sys.argv[2], sys.argv[3])
    # `--rr KERNEL`: only the round-robin kernel (CI runs it as its own job)
    if len(sys.argv) == 3 and sys.argv[1] == "--rr":
        runs = [round_robin_run(sys.argv[2])]
    # `--fail-demo KERNEL`: only the fail-demo kernel, which must be detected as failing (CI runs it when the harness changed)
    elif len(sys.argv) == 3 and sys.argv[1] == "--fail-demo":
        runs = [(sys.argv[2], True, None, "fail-demo kernel (must be detected as failing)")]
    else:
        if len(sys.argv) not in (2, 3, 4):
            print(__doc__, file=sys.stderr)
            return 2
        runs = [(sys.argv[1], False, LOSSY_REQUIRED if os.environ.get("OS_NET_LOSSY") else None, "kernel")]
        if len(sys.argv) >= 3:
            runs.append((sys.argv[2], True, None, "fail-demo kernel (must be detected as failing)"))
        if len(sys.argv) == 4:
            runs.append(round_robin_run(sys.argv[3]))
    failed = 0
    for kernel, expect_fail, required, label in runs:
        lines, status, timed_out, text = run(kernel)
        found = problems(lines, status, timed_out, expect_fail, required)
        found += keep_census(text, label)
        want = os.environ.get("OS_REQUIRE_LINE")
        if want and want not in text and not expect_fail:
            # (KT9) a run meant to exercise a build feature (the allocation-failure sweep) must show that it did, or a kernel built without it passes vacuously
            found.append(f"OS_REQUIRE_LINE: the output has no {want!r}")
        # a recording is kept only for a failing boot (the fail-demo kernel fails by design: it is the acceptance check)
        if LAST_RECORD[0] and os.path.exists(LAST_RECORD[0]):
            if found or expect_fail:
                print(f"recorded: {LAST_RECORD[0]}  (replay: OS_REPLAY={LAST_RECORD[0]} OS_SHARD=k python3 scripts/os_boot_test.py ...)", file=sys.stderr)
            else:
                os.remove(LAST_RECORD[0])
        if os.environ.get("OS_SHOW"):
            for l in text.split("\n"):
                if l.startswith(os.environ["OS_SHOW"]):
                    print(l)
        # (how close each boot came to the machine's commit limit, in the job's log: DL4)
        for l in text.split("\n"):
            if l.startswith("kernel: lowest commit room "):
                print(f"commit-figure: smp{os.environ.get('OS_SMP', '1')} shard={os.environ.get('OS_SHARD', '-')} {l[len('kernel: '):]}")
        # (ODL3: the pair scaling figures of the suite's `benchmarks_run_and_report` in the job's log, so the epic gate's numbers can be recorded in
        # `bench/scaling.tsv`; printed, never judged)
        for name, value, unit in LAST_BENCH:
            if name.startswith("pair_scaling_"):
                print(f"scaling: smp{os.environ.get('OS_SMP', '1')} {name} {value} {unit}")
            # (LOCKWAIT: the latency figures, B1 to B3 of SCHED-SMP-SPEC 3.12, in the job's log, for the record after the epic gate)
            elif name.startswith(("lock_wait_max_", "rt_")) or name == "irq_off_max":
                print(f"latency-figure: smp{os.environ.get('OS_SMP', '1')} {name} {value} {unit}")
        if os.environ.get("OS_BENCH") and not found:
            bench_label = f"smp{os.environ.get('OS_SMP', '1')}"
            with open(os.environ["OS_BENCH"], "a") as f:
                for name, value, unit in LAST_BENCH:
                    f.write(f"{bench_label}\t{name}\t{value}\t{unit}\n")
        want_harts = int(os.environ.get("OS_SMP", "1"))
        if want_harts > 1 and f"harts online: {want_harts}" not in text.split("\n"):
            found.append(f"the kernel did not report 'harts online: {want_harts}'")
        # (the lossy mode runs only the bulk TCP tests, and the net shard only the network tests: the checks for the other tests would fail by design)
        # (and the exhaustion boot runs one test, none of those the checks below look for)
        strict = not expect_fail and not os.environ.get("OS_NET_LOSSY") and SHARD not in ("b", "c", "d", "e", "f", "g", "h", "i", "j", "l", "m", "x") and KPART not in ("threads", "swap")
        # The kernel must have found the AIA (APLIC + IMSIC, OD75); otherwise the interrupt-object test could pass by skipping.
        want_ic = "interrupt controller: AIA"
        if strict and want_ic not in text.split("\n"):
            found.append(f"the kernel did not report '{want_ic}'")
        # IOMMU5 (IOMMU-SPEC 2.5, 7.2): the boot line names a directory mode (Off and Bare would also make a denial test pass or fail
        # for the wrong reason), and the IOMMU self-test was not a skip; when the suite's default-deny test ran, the console carries
        # its fault lines, naming the harness's function, a read and a write.
        if not expect_fail:
            m = IOMMU_BOOT.search(text)
            if not m:
                found.append("the kernel did not print its 'kernel: iommu version=... mode=... caps=0x...' line")
            elif m[3] not in ("1LVL", "2LVL", "3LVL"):
                found.append(f"the IOMMU's directory mode read back is {m[3]}, not a directory: {m[0]!r}")
            if "kernel: iommu self-test skipped" in text:
                found.append("the IOMMU self-test was skipped (the debug translation interface did not work): "
                             + next(l for l in text.split("\n") if "kernel: iommu self-test skipped" in l))
            _, tests_run, _, _, _ = parse(lines)
            if any(n == "iommu_is_on_and_denies_by_default" for n, _, _ in tests_run) and os.environ.get("OS_PCI_TEST") != "0":
                mine = [f for f in LAST_IOMMU_FAULTS if f[1] == IOMMU_TEST_DEV]
                for want in ("read", "write"):
                    if not any(f[3] == want and f[0] == 258 for f in mine):
                        found.append(f"no '## iommu: fault cause=258 dev={IOMMU_TEST_DEV} ... {want}' line "
                                     f"(the IOMMU's lines: {LAST_IOMMU_FAULTS[:8]})")
            # IOMMU8: the negative test of the block function (IOMMU-SPEC 15.1 L1) shows on the console as a fault naming it
            if (any(n == "pci_virtio_outside_its_mapping_faults" and ok for n, ok, _ in tests_run)
                    and os.environ.get("OS_DISK") != "0"):
                if not any(f[1] == PCI_BLK_DEV for f in LAST_IOMMU_FAULTS):
                    found.append(f"no '## iommu: fault ... dev={PCI_BLK_DEV}' line from pci_virtio_outside_its_mapping_faults "
                                 f"(the IOMMU's lines: {LAST_IOMMU_FAULTS[:8]})")
            # IOMMU8: `devmgr` listed the bus the command line built, every time it enumerated it
            found += devmgr_pci_problems()
            # IOMMU12: the hostile-driver matrix's device rig skips only where there is no disk (its second device is the scratch disk)
            if ("matrix: no disk, device rig skipped" in text.split("\n") and os.environ.get("OS_DISK") != "0"
                    and os.environ.get("OS_PCI_TEST") != "0"):
                found.append("the hostile-driver matrix skipped its device rig ('matrix: no disk') in a boot that has the disks")
            # IOMMU10: no unexpected IOMMU fault over the boot
            found += iofault_problems(text, tests_run)
            if SHARD != "k" and strict and not RELEASE_SUITE and not LAST_DEVMGR_PCI and os.environ.get("OS_PCI_TEST") != "0":
                found.append("devmgr printed no '## devmgr: pci' lines (pci_devices_are_found_and_claimed starts it)")
        found += marker_problems(text, strict)
        # On the AIA, device interrupts must have been taken, none on a hart they were not aimed at, and
        # (with several harts) some on a hart other than the boot hart: delivery goes to the hart that asked.
        # (`device_interrupts_arrive_where_asked` is a System test after the wired-source tests: shard a and the whole suite)
        if strict and SHARD not in ("b", "k"):
            m = re.search(r"s6: device interrupts taken (\d+), off the boot hart (\d+), misrouted (\d+)", text)
            if not m:
                found.append("the kernel did not report the device interrupt counts")
            else:
                taken, off, mis = map(int, m.groups())
                if taken == 0 or mis != 0 or (want_harts > 1 and off == 0):
                    found.append(f"AIA interrupt delivery: taken {taken}, off the boot hart {off}, "
                                 f"misrouted {mis} (harts {want_harts})")
        # The disk, looked at from the host once the guest is gone (only when the guest ran the
        # block-driver tests to the end; a timed-out or failing run leaves it half written).
        if (strict and not found and os.environ.get("OS_DISK") != "0" and ran_in_boot("blk_round_trip")
                and LAST_DISK[0]):
            found += check_disk(LAST_DISK[0])
            if LAST_DISK2[0] and SHARD != "k":  # (the kernel-only boot does not run the filesystem tests that format it)
                found += fsck_second_disk()
        # The device manager found the disk (or, with OS_DISK=0, found none and started nothing).
        if strict and SHARD != "k":  # (the servers these checks look for are System tests: a kernel-only boot has none)
            want_dm = ("s6: devmgr: no block device" if os.environ.get("OS_DISK") == "0"
                       else "s6: devmgr found the disk")
            if want_dm not in text:
                found.append(f"the device manager test did not report '{want_dm}'")
            if (os.environ.get("OS_DISK") != "0"
                    and "s6: devmgr served two block devices" not in text):
                found.append("the device manager did not serve two block devices at once")
            # the disk filesystem server (FS-SPEC 5c) must have run its full path, not skipped for want of a disk
            if (os.environ.get("OS_DISK") != "0"
                    and "fs: fsd kept its files across a restart" not in text):
                found.append("the disk filesystem server test did not run to its end")
            # the volume manager (FS-SPEC 5d, 5e): the junk disk was ignored and the table named the volume
            if os.environ.get("OS_DISK") != "0":
                for want in (r"fs: volmgr served the volume by the table and after a restart",
                             r"volmgr: t=\d+ device 0: not a doofs volume \(probe \d+ took \d+ ms, \d+ ms in all[^)]*\), ignored"):
                    if not re.search(want, text):
                        found.append(f"the volume manager tests did not report {want!r}")
            # the wall-clock service (FS-SPEC step C1) must have seen both the RTC and the no-RTC case
            if "clock: the clock service reported the RTC and the Unset case" not in text:
                found.append("the clock service test did not run to its end")
        # (shard c has no other check of its disk work: the volume manager's retry test, which moved to it from shard a, must not have skipped)
        if (SHARD == "c" and not expect_fail and os.environ.get("OS_DISK") != "0"
                and "fs: volmgr retried a device that was busy and published only mounted volumes" not in text):
            found.append("the volume manager's retry test did not report 'fs: volmgr retried a device that was busy and published only mounted volumes'")
        # The C library (S7c): the guest's transcript must equal the same C program run on the host.
        if not expect_fail:
            found += net_problems(text)
        if strict and SHARD != "k":
            found += c_transcript_problems(text)
            found += lua_transcript_problems(text)
        if found:
            found += oversubscribed_note()
            failed = 1
            # (the log goes to a file too, for CI to keep as an artifact and for a person to read: KT2)
            try:
                os.makedirs("target/fail-logs", exist_ok=True)
                with open(f"target/fail-logs/{re.sub(r'[^a-z0-9]+', '-', label.lower())}-{int(time.time())}.log", "w") as lf:
                    lf.write("\n".join(found) + "\n--- serial output ---\n" + text)
            except OSError:
                pass
            print(f"os boot test FAILED for {label}:", *found, sep="\n  ", file=sys.stderr)
            print("--- serial output ---", text, sep="\n", file=sys.stderr)
        else:
            m = re.search(r"^iofaults: suite (\d+)$", text, re.M)
            faults = f", IOMMU faults {m[1]}, all in deliberate-fault tests" if m else ""
            print(f"os boot test passed: {label} ({len(parse(lines)[1])} tests, exit status {status}{faults})")
            # where the time goes (guest milliseconds per test, from the suite's `tt:` lines): the smoke budget is watched from here
            tts = []
            for l in text.split("\n"):
                if l.startswith("tt: "):
                    parts = l.split()
                    if len(parts) == 3 and parts[2].isdigit():
                        tts.append((int(parts[2]), parts[1]))
            if tts:
                tts.sort(reverse=True)
                print(f"suite guest time: {sum(t for t, _ in tts) / 1000:.0f} s over {len(tts)} tests; slowest: "
                      + ", ".join(f"{n} {t / 1000:.1f} s" for t, n in tts[:6]))
            for l in lines:
                if m := SLOW.match(l):
                    print(f"note: {m[1]}: {m[2]}")
            # T286 (T209): a volume server that took seconds to mount and say ready passes now (the tests wait out the volume
            # manager's budgets), so a slow one is said here, with any host pause the detector saw, for the next one to be read
            slow = [int(m[1]) for m in re.finditer(r"volmgr: t=\d+ volume \S+: ready in (\d+) ms", text) if int(m[1]) >= 5000]
            if slow:
                pauses = len(re.findall(r"##PAUSE", text))
                print(f"note: a volume server took {max(slow)} ms to be ready ({len(slow)} slow of the volume manager's starts; "
                      f"{pauses} host pauses seen)")
    return failed


if __name__ == "__main__":
    # (OD183: an overcommitted run's closing note is host_cores's, at exit)
    sys.exit(main())

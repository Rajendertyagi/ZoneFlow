use super::*;
use crate::core::config::{Profile, Zone};

fn zone(id: i32, x: f32, y: f32, w: f32, h: f32) -> Zone {
    Zone::new(id, "", "", x, y, w, h)
}

fn zone_gap(id: i32, x: f32, y: f32, w: f32, h: f32, gap: i32) -> Zone {
    let mut z = zone(id, x, y, w, h);
    z.gap = gap;
    z
}

#[test]
fn zone_pixels_applies_gap_symmetrically() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };
    let left = zone_pixels(&zone_gap(1, 0.0, 0.0, 50.0, 100.0, 10), area);
    let right = zone_pixels(&zone_gap(2, 50.0, 0.0, 50.0, 100.0, 10), area);
    assert_eq!(
        left,
        Rect {
            x: 10,
            y: 10,
            w: 485,
            h: 780
        }
    );
    assert_eq!(
        right,
        Rect {
            x: 505,
            y: 10,
            w: 485,
            h: 780
        }
    );
    // The gap between the two zones is exactly 10 px (495 -> 505).
    assert_eq!(left.x + left.w + 10, right.x);
}

#[test]
fn zone_pixels_mixed_per_zone_gaps_interior_space_is_sum_of_halves() {
    // Adjacent zones with different gaps: interior space = half of each
    // zone's gap. Left gap 8 (half 4 on its right/interior edge), right
    // gap 0 (half 0 on its left/interior edge) => 4px at 3840w.
    let area = Rect {
        x: 0,
        y: 0,
        w: 3840,
        h: 2160,
    };
    let left = zone_pixels(&zone_gap(1, 0.0, 0.0, 50.0, 100.0, 8), area);
    let right = zone_pixels(&zone_gap(2, 50.0, 0.0, 50.0, 100.0, 0), area);
    assert_eq!(right.x - (left.x + left.w), 4, "interior space = 4 + 0");
    // Outer edges: left zone full gap 8 at x=0 edge; right zone gap 0
    // at the right work-area edge.
    assert_eq!(left.x, 8);
    assert_eq!(right.x + right.w, 3840);
    // compute_zones uses each zone's own gap too.
    let profile = Profile {
        name: "test".into(),
        hotkey: String::new(),
        zones: vec![
            zone_gap(1, 0.0, 0.0, 50.0, 100.0, 8),
            zone_gap(2, 50.0, 0.0, 50.0, 100.0, 0),
        ],
    };
    let computed = compute_zones(&profile, area);
    assert_eq!(computed[0].1, left);
    assert_eq!(computed[1].1, right);
}

#[test]
fn zone_pixels_clamps_to_minimum_size() {
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };
    let tiny = zone_pixels(&zone(1, 0.0, 0.0, 1.0, 1.0), area);
    assert_eq!(tiny.w, 100);
    assert_eq!(tiny.h, 100);
}

#[test]
fn zone_pixels_respects_area_offset() {
    let area = Rect {
        x: 100,
        y: 50,
        w: 1000,
        h: 800,
    };
    let r = zone_pixels(&zone(1, 0.0, 0.0, 100.0, 100.0), area);
    assert_eq!(
        r,
        Rect {
            x: 100,
            y: 50,
            w: 1000,
            h: 800
        }
    );
}

#[test]
fn compute_zones_preserves_ids_and_order() {
    let profile = Profile {
        name: "test".into(),
        hotkey: String::new(),
        zones: vec![
            zone(7, 0.0, 0.0, 50.0, 100.0),
            zone(3, 50.0, 0.0, 50.0, 100.0),
        ],
    };
    let area = Rect {
        x: 0,
        y: 0,
        w: 1000,
        h: 800,
    };
    let computed = compute_zones(&profile, area);
    assert_eq!(computed.len(), 2);
    assert_eq!(computed[0].0, 7);
    assert_eq!(computed[1].0, 3);
    assert_eq!(computed[0].1, zone_pixels(&profile.zones[0], area));
    assert_eq!(zone_by_id(&computed, 3), Some(computed[1].1));
    assert_eq!(zone_by_id(&computed, 99), None);
}

#[test]
fn zone_at_finds_containing_zone() {
    let zones = vec![
        (
            1,
            Rect {
                x: 0,
                y: 0,
                w: 100,
                h: 100,
            },
        ),
        (
            2,
            Rect {
                x: 100,
                y: 0,
                w: 100,
                h: 100,
            },
        ),
    ];
    assert_eq!(zone_at(&zones, 50, 50), Some(1));
    assert_eq!(zone_at(&zones, 150, 50), Some(2));
    // The shared edge belongs to the right-hand zone (half-open intervals).
    assert_eq!(zone_at(&zones, 100, 50), Some(2));
    assert_eq!(zone_at(&zones, 500, 500), None);
}

#[test]
fn zones_span_union_is_bounding_box() {
    let a = Rect {
        x: 0,
        y: 10,
        w: 100,
        h: 50,
    };
    let b = Rect {
        x: 100,
        y: 0,
        w: 80,
        h: 120,
    };
    // Adjacent zones: union spans both, order-independent.
    let expected = Rect {
        x: 0,
        y: 0,
        w: 180,
        h: 120,
    };
    assert_eq!(zones_span_union(a, b), expected);
    assert_eq!(zones_span_union(b, a), expected);
    // Disjoint zones: the gap is included in the bounding box.
    let c = Rect {
        x: 300,
        y: 200,
        w: 50,
        h: 50,
    };
    assert_eq!(
        zones_span_union(a, c),
        Rect {
            x: 0,
            y: 10,
            w: 350,
            h: 240
        }
    );
    // Nested and identical rects collapse to the outer rect.
    let inner = Rect {
        x: 10,
        y: 20,
        w: 10,
        h: 10,
    };
    assert_eq!(zones_span_union(a, inner), a);
    assert_eq!(zones_span_union(a, a), a);
    // Negative origins (secondary monitor) work.
    let neg = Rect {
        x: -200,
        y: -50,
        w: 100,
        h: 100,
    };
    assert_eq!(
        zones_span_union(neg, a),
        Rect {
            x: -200,
            y: -50,
            w: 300,
            h: 110
        }
    );
}

#[test]
fn find_shared_boundaries_detects_vertical_divider() {
    let zones = vec![
        zone(1, 0.0, 0.0, 50.0, 100.0),
        zone(2, 50.0, 0.0, 50.0, 100.0),
    ];
    let boundaries = find_shared_boundaries(&zones, 1.5);
    assert_eq!(boundaries.len(), 1);
    assert_eq!(
        boundaries[0],
        SharedBoundary::Vertical {
            at: 50.0,
            start: 0.0,
            end: 100.0
        }
    );
}

#[test]
fn find_shared_boundaries_detects_grid_dividers() {
    let zones = vec![
        zone(1, 0.0, 0.0, 50.0, 50.0),
        zone(2, 50.0, 0.0, 50.0, 50.0),
        zone(3, 0.0, 50.0, 50.0, 50.0),
        zone(4, 50.0, 50.0, 50.0, 50.0),
    ];
    let boundaries = find_shared_boundaries(&zones, 1.5);
    assert_eq!(boundaries.len(), 2);
    assert!(boundaries.contains(&SharedBoundary::Vertical {
        at: 50.0,
        start: 0.0,
        end: 100.0
    }));
    assert!(boundaries.contains(&SharedBoundary::Horizontal {
        at: 50.0,
        start: 0.0,
        end: 100.0
    }));
}

#[test]
fn find_shared_boundaries_tolerates_small_gaps() {
    let zones = vec![
        zone(1, 0.0, 0.0, 49.5, 100.0),
        zone(2, 50.0, 0.0, 50.0, 100.0),
    ];
    let boundaries = find_shared_boundaries(&zones, 1.5);
    assert_eq!(boundaries.len(), 1);
    assert_eq!(boundaries[0].position(), 49.5);
    assert_eq!(boundaries[0].span(), (0.0, 100.0));
}

#[test]
fn snapping_uses_25_50_75_guides() {
    assert_eq!(snap_to_default_points(24.2, 1.5), 25.0);
    assert_eq!(snap_to_default_points(51.0, 1.5), 50.0);
    assert_eq!(snap_to_default_points(74.0, 1.5), 75.0);
    assert_eq!(snap_to_default_points(40.0, 1.5), 40.0);
    assert_eq!(snap_to_default_points(50.0, 0.0), 50.0);
}

#[test]
fn percent_and_pixel_conversion_round_trip() {
    assert_eq!(percent_to_pixel(25.0, 1920), 480);
    assert_eq!(percent_to_pixel(33.333, 1000), 333);
    assert_eq!(pixel_to_percent(480, 1920), 25.0);
    assert_eq!(pixel_to_percent(0, 0), 0.0);
}

#[test]
fn dwm_border_offsets_and_compensation() {
    let win = Rect {
        x: 100,
        y: 100,
        w: 800,
        h: 600,
    };
    let dwm = Rect {
        x: 104,
        y: 103,
        w: 792,
        h: 594,
    };
    let borders = border_offsets(win, dwm);
    assert_eq!(borders, (4, 3, 4, 3));
    let target = compensate_rect(
        Rect {
            x: 200,
            y: 150,
            w: 400,
            h: 300,
        },
        borders,
    );
    assert_eq!(
        target,
        Rect {
            x: 196,
            y: 147,
            w: 408,
            h: 306
        }
    );
}

#[test]
fn dwm_border_offsets_clamp_negative_values() {
    let win = Rect {
        x: 0,
        y: 0,
        w: 100,
        h: 100,
    };
    let dwm = Rect {
        x: -5,
        y: -5,
        w: 110,
        h: 110,
    };
    assert_eq!(border_offsets(win, dwm), (0, 0, 0, 0));
}

#[test]
fn mover_delta_table() {
    let zone = Rect {
        x: 100,
        y: 100,
        w: 400,
        h: 300,
    };
    // Exact frame needs no correction.
    assert_eq!(mover_delta(zone, zone), (0, 0, 0, 0));
    // Per-edge drift.
    assert_eq!(
        mover_delta(
            zone,
            Rect {
                x: 90,
                y: 110,
                w: 380,
                h: 320,
            },
        ),
        (10, -10, 20, -20)
    );
    // Minimized sentinel visible frame (160x28 at -32000,-32000):
    // delta computed without panic.
    assert_eq!(
        mover_delta(
            Rect {
                x: 300,
                y: 250,
                w: 500,
                h: 400,
            },
            Rect {
                x: -32000,
                y: -32000,
                w: 160,
                h: 28,
            },
        ),
        (32300, 32250, 340, 372)
    );
    // Negative coordinates.
    assert_eq!(
        mover_delta(
            Rect {
                x: -500,
                y: -400,
                w: 300,
                h: 200,
            },
            Rect {
                x: -480,
                y: -420,
                w: 280,
                h: 220,
            },
        ),
        (-20, 20, 20, -20)
    );
}

#[test]
fn nearest_zone_in_direction_moves_across_a_2x2_grid() {
    let zones = vec![
        zone(1, 0.0, 0.0, 50.0, 50.0),   // top-left
        zone(2, 50.0, 0.0, 50.0, 50.0),  // top-right
        zone(3, 0.0, 50.0, 50.0, 50.0),  // bottom-left
        zone(4, 50.0, 50.0, 50.0, 50.0), // bottom-right
    ];
    assert_eq!(nearest_zone_in_direction(&zones, 0, 1, 0), Some(1)); // right
    assert_eq!(nearest_zone_in_direction(&zones, 1, -1, 0), Some(0)); // left
    assert_eq!(nearest_zone_in_direction(&zones, 0, 0, 1), Some(2)); // down
    assert_eq!(nearest_zone_in_direction(&zones, 2, 0, -1), Some(0)); // up
}

#[test]
fn nearest_zone_in_direction_respects_edges_and_zero_direction() {
    let zones = vec![
        zone(1, 0.0, 0.0, 50.0, 100.0),
        zone(2, 50.0, 0.0, 50.0, 100.0),
    ];
    // No zone to the left of the first one, nor above/below either one.
    assert_eq!(nearest_zone_in_direction(&zones, 0, -1, 0), None);
    assert_eq!(nearest_zone_in_direction(&zones, 1, 1, 0), None);
    assert_eq!(nearest_zone_in_direction(&zones, 0, 0, -1), None);
    assert_eq!(nearest_zone_in_direction(&zones, 0, 0, 0), None);
}

#[test]
fn nearest_zone_in_direction_picks_closest_of_several() {
    // Left half plus two right-hand quarters: moving right from the left
    // zone should land on the nearer (upper) quarter.
    let zones = vec![
        zone(1, 0.0, 0.0, 50.0, 100.0),
        zone(2, 50.0, 0.0, 50.0, 50.0),
        zone(3, 50.0, 50.0, 50.0, 50.0),
    ];
    assert_eq!(nearest_zone_in_direction(&zones, 0, 1, 0), Some(1));
}

// --- WS-A regression tests ---

#[test]
fn text_to_events_uses_unicode_not_ascii_as_vk() {
    // Lowercase 'a' (0x61) must be a Unicode code unit, never VK 0x61
    // (which is VK_NUMPAD1). This is the core of bug B1.
    assert_eq!(text_to_events("a"), vec![KeyEvent::Unicode(0x61)]);
    // Uppercase and punctuation are preserved as their code units.
    assert_eq!(
        text_to_events("A!"),
        vec![KeyEvent::Unicode(0x41), KeyEvent::Unicode(0x21)]
    );
}

#[test]
fn text_to_events_preserves_non_ascii() {
    // Non-ASCII was silently dropped by the old `if c.is_ascii()` filter.
    let events = text_to_events("é中");
    assert_eq!(
        events,
        vec![KeyEvent::Unicode(0x00E9), KeyEvent::Unicode(0x4E2D)]
    );
}

#[test]
fn keys_to_events_maps_lowercase_chord_to_uppercase_vk() {
    // `^a` must produce Ctrl+VK_A (0x41), not Ctrl+0x61. Bug B1 chord half.
    assert_eq!(keys_to_events("^a"), vec![KeyEvent::Chord(0x11, 0x41)]);
    assert_eq!(keys_to_events("^t"), vec![KeyEvent::Chord(0x11, 0x54)]);
    assert_eq!(keys_to_events("{ENTER}"), vec![KeyEvent::Vk(0x0D)]);
    assert_eq!(keys_to_events("{F5}"), vec![KeyEvent::Vk(0x74)]);
}

#[test]
fn keys_to_events_ignores_unrecognised_tokens() {
    assert!(keys_to_events("not a token").is_empty());
    assert!(keys_to_events("^é").is_empty()); // non-ASCII chord ignored
}

#[test]
fn keys_to_events_rejects_punctuation_chords() {
    // Doc says generic ^X is a letter/digit; punctuation must not become a
    // bogus VK ('!' = 0x21 is VK_PRIOR, '-' = 0x2D is VK_INSERT).
    assert!(keys_to_events("^!").is_empty());
    assert!(keys_to_events("^-").is_empty());
    // Digits remain valid.
    assert_eq!(
        keys_to_events("^1"),
        vec![KeyEvent::Chord(0x11, b'1' as u16)]
    );
}

#[test]
fn launch_target_prefers_full_path_then_falls_back_to_exe() {
    let mut z = Zone::new(1, "", "app.exe", 0.0, 0.0, 50.0, 100.0);
    assert_eq!(launch_target(&z), "app.exe");
    z.path = r"C:\Program Files\Vendor\app.exe".into();
    assert_eq!(launch_target(&z), r"C:\Program Files\Vendor\app.exe");
    z.path = "   ".into(); // whitespace-only treated as empty
    assert_eq!(launch_target(&z), "app.exe");
}

// --- BAT/CMD launcher pure helpers ---

#[test]
fn launch_spec_always_prefers_the_script_over_the_exe() {
    let mut z = Zone::new(1, "App", "app.exe", 0.0, 0.0, 50.0, 100.0);
    z.path = r"C:\App\app.exe".into();
    // No launcher: legacy EXE behavior (full path wins).
    assert_eq!(launch_spec(&z), LaunchSpec::Exe(r"C:\App\app.exe"));

    // With a launcher: the script is the launch target even though both
    // exe and path are set. The EXE can never be substituted for it.
    z.launcher_path = r"C:\Scripts\run.bat".into();
    assert_eq!(launch_spec(&z), LaunchSpec::Script(r"C:\Scripts\run.bat"));

    // Whitespace-only launcher is treated as absent (legacy behavior).
    z.launcher_path = "   ".into();
    assert_eq!(launch_spec(&z), LaunchSpec::Exe(r"C:\App\app.exe"));
}

fn candidate(hwnd: isize, pid: u32, class: &str, path: &str) -> CandidateWindow {
    CandidateWindow {
        hwnd,
        pid,
        class: class.into(),
        process_path: path.into(),
        title: format!("window-{hwnd}"),
        rect: Rect::default(),
    }
}

#[test]
fn validate_script_path_accepts_bat_and_cmd_case_insensitively() {
    assert!(validate_script_path(r"C:\Scripts\run.bat").is_ok());
    assert!(validate_script_path(r"C:\Scripts\RUN.CMD").is_ok());
    assert!(validate_script_path("  C:\\Scripts\\run.cmd  ").is_ok());
}

#[test]
fn validate_script_path_rejects_empty_bad_extension_and_metacharacters() {
    assert_eq!(validate_script_path("   "), Err(ScriptPathError::Empty));
    assert_eq!(
        validate_script_path(r"C:\Scripts\run.exe"),
        Err(ScriptPathError::BadExtension)
    );
    for c in CMD_METACHARACTERS {
        let path = format!(r"C:\Scripts\run{c}me.bat");
        assert_eq!(
            validate_script_path(&path),
            Err(ScriptPathError::Metacharacter(c)),
            "metacharacter {c} must be rejected"
        );
    }
    // Every rejection carries a clear, non-empty message.
    assert!(!ScriptPathError::BadExtension.message().is_empty());
    assert!(ScriptPathError::Metacharacter('&').message().contains('&'));
}

#[test]
fn validate_script_path_rejects_quotes_and_control_characters() {
    // A double quote would close the `cmd.exe /c "<script>"` quoting.
    let quoted = "C:\\Scripts\\run\"me.bat";
    assert_eq!(
        validate_script_path(quoted),
        Err(ScriptPathError::UnsafeCharacter('"'))
    );
    assert_eq!(
        ScriptPathError::UnsafeCharacter('"').message(),
        "path contains a double quote"
    );

    // Control characters can terminate or inject a command line. Test a
    // newline and a NUL; the message must not embed the raw control char.
    for c in ['\n', '\r', '\0', '\u{1b}'] {
        let path = format!("C:\\Scripts\\run{c}me.bat");
        assert_eq!(
            validate_script_path(&path),
            Err(ScriptPathError::UnsafeCharacter(c)),
            "control character U+{:04X} must be rejected",
            c as u32
        );
        let message = ScriptPathError::UnsafeCharacter(c).message();
        assert!(message.contains("control character"));
        assert!(
            !message.contains(c),
            "message must not embed a raw control char"
        );
    }
}

#[test]
fn is_cmd_executable_checks_basename_only() {
    assert!(is_cmd_executable(r"C:\Windows\System32\cmd.exe"));
    assert!(is_cmd_executable(r"C:\Windows\System32\CMD.EXE"));
    assert!(is_cmd_executable("/usr/bin/cmd.exe"));
    assert!(!is_cmd_executable(r"C:\Windows\System32\cmd.exe.bak"));
    assert!(!is_cmd_executable(r"C:\Tools\notcmd.exe"));
    assert!(!is_cmd_executable(""));
}

#[test]
fn console_and_conhost_are_recognized_case_insensitively() {
    assert!(is_console_class("ConsoleWindowClass"));
    assert!(is_console_class("consolewindowclass"));
    assert!(!is_console_class("Chrome_WidgetWin_1"));
    assert!(is_conhost_path(r"C:\Windows\System32\conhost.exe"));
    assert!(is_conhost_path(r"C:\Windows\System32\CONHOST.EXE"));
    assert!(!is_conhost_path(r"C:\Windows\System32\cmd.exe"));
}

#[test]
fn filter_job_windows_keeps_only_job_pids_and_excludes_console() {
    let cmd_pid = 100;
    let windows = vec![
        candidate(1, 100, "ConsoleWindowClass", r"C:\Windows\System32\cmd.exe"), // cmd console
        candidate(
            2,
            101,
            "ConsoleWindowClass",
            r"C:\Windows\System32\conhost.exe",
        ), // conhost
        candidate(
            3,
            200,
            "Chrome_WidgetWin_1",
            r"C:\Program Files\App\app.exe",
        ), // app
        candidate(4, 999, "Chrome_WidgetWin_1", r"C:\Other\unrelated.exe"),      // unrelated
        candidate(
            5,
            201,
            "ConsoleWindowClass",
            r"C:\Program Files\App\app.exe",
        ), // app's console class
    ];
    let job_pids = [100, 101, 200, 201];
    let filtered = filter_job_windows(&windows, &job_pids, cmd_pid);
    // Only the real app window (hwnd 3) survives: cmd PID, conhost class,
    // unrelated PID and console-class windows are all excluded.
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].hwnd, 3);
    assert_eq!(filtered[0].pid, 200);
}

#[test]
fn filter_job_windows_excludes_conhost_by_path_even_without_console_class() {
    let windows = vec![
        candidate(1, 101, "SomeOtherClass", r"C:\Windows\System32\conhost.exe"),
        candidate(2, 200, "AppClass", r"C:\App\app.exe"),
    ];
    let filtered = filter_job_windows(&windows, &[101, 200], 100);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].hwnd, 2);
}

#[test]
fn filter_job_windows_keeps_iconic_candidate_with_minimized_rect() {
    // A script-launched window that starts minimized reaches attribution
    // via the allow-iconic enumeration with its minimized `GetWindowRect`
    // (sentinel position, small rect). Attribution decides on PID/class/
    // path only, never on the rect, so the candidate must survive
    // filtering and attribute as the single window.
    let mut iconic = candidate(7, 200, "AppClass", r"C:\App\app.exe");
    iconic.rect = Rect {
        x: -32000,
        y: -32000,
        w: 160,
        h: 28,
    };
    let windows = vec![
        iconic.clone(),
        candidate(8, 999, "AppClass", r"C:\Other\unrelated.exe"),
    ];
    let filtered = filter_job_windows(&windows, &[200], 100);
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].hwnd, 7);
    assert_eq!(filtered[0].pid, 200);
    assert_eq!(filtered[0].rect, iconic.rect);
    assert_eq!(
        decide_attribution(filtered),
        AttributionDecision::Single(iconic)
    );
}

#[test]
fn decide_attribution_handles_one_many_none_and_dedups() {
    let a = candidate(1, 200, "AppClass", r"C:\App\a.exe");
    let b = candidate(2, 201, "AppClass", r"C:\App\b.exe");
    assert_eq!(decide_attribution(vec![]), AttributionDecision::None);
    assert_eq!(
        decide_attribution(vec![a.clone()]),
        AttributionDecision::Single(a.clone())
    );
    // A duplicate HWND must not create a false ambiguity.
    assert_eq!(
        decide_attribution(vec![a.clone(), a.clone()]),
        AttributionDecision::Single(a.clone())
    );
    assert_eq!(
        decide_attribution(vec![a.clone(), b.clone()]),
        AttributionDecision::Ambiguous(vec![a, b])
    );
}

#[test]
fn describe_windows_includes_pid_class_path_and_title() {
    let w = candidate(7, 200, "AppClass", r"C:\App\app.exe");
    let text = describe_windows(&[w]);
    assert!(text.contains("window-7"));
    assert!(text.contains("pid 200"));
    assert!(text.contains("AppClass"));
    assert!(text.contains(r"C:\App\app.exe"));
    let untitled = CandidateWindow {
        title: String::new(),
        ..candidate(8, 201, "C", "")
    };
    let text = describe_windows(&[untitled]);
    assert!(text.contains("<untitled>"));
    assert!(text.contains("<unknown>"));
}

// --- F3: zone stack membership/order (pure) ---

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect { x, y, w, h }
}

#[test]
fn zone_stack_order_centre_inside_and_order_preserved() {
    let zone = rect(0, 0, 100, 100);
    let windows = vec![
        (30, rect(10, 10, 20, 20)),   // centre inside
        (10, rect(200, 200, 20, 20)), // outside entirely
        (20, rect(40, 40, 20, 20)),   // centre inside
    ];
    // Enumeration order preserved (not sorted by hwnd).
    assert_eq!(zone_stack_order(&windows, zone), vec![30, 20]);
    assert!(zone_stack_order(&[], zone).is_empty());
}

#[test]
fn zone_stack_order_majority_overlap_and_strict_threshold() {
    let zone = rect(0, 0, 100, 100);
    // Mostly inside the zone (90% of its area): member.
    let windows = vec![(1, rect(10, 0, 100, 100))];
    assert_eq!(zone_stack_order(&windows, zone), vec![1]);
    // Exactly half inside (centre on the zone edge, excluded by the
    // half-open centre test) is NOT > 50%: excluded.
    let half = vec![(2, rect(50, 0, 100, 100))]; // 50x100 of 100x100 = 50%
    assert!(zone_stack_order(&half, zone).is_empty());
    // Less than half inside.
    let less = vec![(3, rect(80, 0, 100, 100))]; // 20%
    assert!(zone_stack_order(&less, zone).is_empty());
    // Large overlap but centre outside the zone: the overlapping
    // fraction is necessarily <= 50% (45% here), so excluded.
    let wide = vec![(4, rect(10, 0, 200, 100))];
    assert!(zone_stack_order(&wide, zone).is_empty());
}

#[test]
fn zone_stack_order_zero_area_guard() {
    let zone = rect(0, 0, 100, 100);
    // Zero-area window whose point (centre) is inside: included by centre.
    let inside = vec![(1, rect(50, 50, 0, 0))];
    assert_eq!(zone_stack_order(&inside, zone), vec![1]);
    // Zero-area outside: no ratio computed, excluded (no div-by-zero).
    let outside = vec![(2, rect(500, 500, 0, 0))];
    assert!(zone_stack_order(&outside, zone).is_empty());
    // Zero-width but tall window straddling: area 0 -> centre only.
    let straddle = vec![(3, rect(50, -50, 0, 200))]; // centre (50,50) inside
    assert_eq!(zone_stack_order(&straddle, zone), vec![3]);
}

#[test]
fn duplicate_app_assignments_groups_same_exe_and_path() {
    let profile = Profile {
        name: "test".into(),
        hotkey: String::new(),
        zones: vec![
            Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0),
            Zone::new(2, "", "CHROME.EXE", 50.0, 0.0, 50.0, 100.0), // case-insensitive dup
            Zone::new(3, "", "code.exe", 0.0, 0.0, 50.0, 100.0),
        ],
    };
    let dups = duplicate_app_assignments(&profile);
    assert_eq!(dups.len(), 1);
    assert_eq!(dups[0].0, "chrome.exe");
    assert_eq!(dups[0].1, vec![1, 2]);
}

#[test]
fn duplicate_app_assignments_empty_for_distinct_apps() {
    let profile = Profile {
        name: "test".into(),
        hotkey: String::new(),
        zones: vec![
            Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0),
            Zone::new(2, "", "code.exe", 50.0, 0.0, 50.0, 100.0),
        ],
    };
    assert!(duplicate_app_assignments(&profile).is_empty());
}

#[test]
fn duplicate_app_assignments_detects_mixed_path_and_exe_zones() {
    // One zone stores a full path, the other only the exe name: both refer
    // to the same app and must be grouped (the old path-keyed helper missed this).
    let mut with_path = Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
    with_path.path = r"C:\Program Files\Google\Chrome\chrome.exe".into();
    let exe_only = Zone::new(2, "", "chrome.exe", 50.0, 0.0, 50.0, 100.0);
    let profile = Profile {
        name: "test".into(),
        hotkey: String::new(),
        zones: vec![with_path, exe_only],
    };
    let dups = duplicate_app_assignments(&profile);
    assert_eq!(dups.len(), 1);
    assert_eq!(dups[0].0, "chrome.exe");
    assert_eq!(dups[0].1, vec![1, 2]);
}

#[test]
fn duplicate_app_assignments_ignores_distinct_installations() {
    // Two genuinely different installations sharing an exe name resolve to
    // different windows via exact path matching — no warning should fire.
    let mut a = Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
    a.path = r"C:\Program Files\Google\Chrome\chrome.exe".into();
    let mut b = Zone::new(2, "", "chrome.exe", 50.0, 0.0, 50.0, 100.0);
    b.path = r"D:\Portable\Chrome\chrome.exe".into();
    let profile = Profile {
        name: "test".into(),
        hotkey: String::new(),
        zones: vec![a, b],
    };
    assert!(duplicate_app_assignments(&profile).is_empty());
}

#[test]
fn duplicate_app_assignments_groups_identical_paths() {
    // Same path expressed with different case and separators is still a
    // duplicate (both zones resolve to the same window).
    let mut a = Zone::new(1, "", "chrome.exe", 0.0, 0.0, 50.0, 100.0);
    a.path = r"C:\Chrome\chrome.exe".into();
    let mut b = Zone::new(2, "", "chrome.exe", 50.0, 0.0, 50.0, 100.0);
    b.path = "c:/chrome/chrome.exe".into();
    let profile = Profile {
        name: "test".into(),
        hotkey: String::new(),
        zones: vec![a, b],
    };
    let dups = duplicate_app_assignments(&profile);
    assert_eq!(dups.len(), 1);
    assert_eq!(dups[0].1, vec![1, 2]);
}

#[test]
fn window_matches_zone_size_and_centre_matrix() {
    let zones: Vec<(i32, Rect)> = vec![
        (
            1,
            Rect {
                x: 0,
                y: 0,
                w: 960,
                h: 1040,
            },
        ),
        (
            2,
            Rect {
                x: 960,
                y: 0,
                w: 960,
                h: 1040,
            },
        ),
    ];
    // Exact zone size, centre inside the zone.
    assert!(window_matches_zone(
        Rect {
            x: 0,
            y: 0,
            w: 960,
            h: 1040
        },
        &zones
    ));
    // Within 2px on both axes still matches.
    assert!(window_matches_zone(
        Rect {
            x: 1,
            y: 2,
            w: 958,
            h: 1042
        },
        &zones
    ));
    assert!(window_matches_zone(
        Rect {
            x: 0,
            y: 0,
            w: 962,
            h: 1038
        },
        &zones
    ));
    // 3px off on either axis does not match.
    assert!(!window_matches_zone(
        Rect {
            x: 0,
            y: 0,
            w: 957,
            h: 1040
        },
        &zones
    ));
    assert!(!window_matches_zone(
        Rect {
            x: 0,
            y: 0,
            w: 960,
            h: 1043
        },
        &zones
    ));
    // Zone-sized but centre outside every zone (e.g. dragged off to
    // a second monitor): not snapped.
    assert!(!window_matches_zone(
        Rect {
            x: 2000,
            y: 0,
            w: 960,
            h: 1040
        },
        &zones
    ));
    // Centre inside the second zone with that zone's size matches.
    assert!(window_matches_zone(
        Rect {
            x: 968,
            y: 8,
            w: 960,
            h: 1040
        },
        &zones
    ));
    // Span-union snap: rect equals the bbox of both zones (F6).
    assert!(window_matches_zone(
        Rect {
            x: 0,
            y: 0,
            w: 1920,
            h: 1040
        },
        &zones
    ));
    // Near-miss union (20px narrower / shifted) does not match.
    assert!(!window_matches_zone(
        Rect {
            x: 0,
            y: 0,
            w: 1900,
            h: 1040
        },
        &zones
    ));
    assert!(!window_matches_zone(
        Rect {
            x: 10,
            y: 0,
            w: 1920,
            h: 1040
        },
        &zones
    ));
    // Degenerate rects and empty zone lists never match.
    assert!(!window_matches_zone(Rect::default(), &zones));
    assert!(!window_matches_zone(
        Rect {
            x: 0,
            y: 0,
            w: 960,
            h: 1040
        },
        &[]
    ));
}

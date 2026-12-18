//! virtx's own programs in a sandbox, against the fixture's `virtx-stdio`: `/abin`, the programs
//! a sandbox is made with, from `abin/` beside the server, and `/alib`, the libraries a GPU
//! sandbox's programs load, from `alib/` beside it. The fixture always has `abin/`; it has
//! `alib/` only once `cargo xtask build alib` has run, so the tests that need it are
//! ignored without it.

use virtx::{Client, Files, ImageJobEnd, ImageJobEntry, SandboxCreateArgs};

mod common;

use common::{ALPINE, run};

/// The image Debian's tests run in, for a guest on glibc.
const DEBIAN: &str = "debian:bookworm-slim";

/// Pull `reference` onto the server unless it is there already.
fn pulled(client: &Client, reference: &str) {
    if common::tagged(client, reference).is_some() {
        return;
    }
    let mut log = client.pull_image(reference, None).log();
    let mut last = None;
    while let Some(entry) = log.wait_next() {
        last = Some(entry.unwrap().entry);
    }
    assert!(
        matches!(
            last,
            Some(ImageJobEntry::End(ImageJobEnd {
                digest: Some(_),
                ..
            }))
        ),
        "pulling {reference}"
    );
}

/// The programs a sandbox is made with are its `/abin`, read-only and first on `PATH`, with what
/// each program is beside it, and no others.
#[test]
fn a_sandbox_runs_the_programs_in_abin_by_name() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(
            &SandboxCreateArgs::new(ALPINE)
                .abin("index")
                .abin("docread")
                .abin("display"),
        )
        .wait()
        .unwrap();
    assert_eq!(sandbox.info().abins, ["index", "docread", "display"]);

    assert_eq!(
        run(&sandbox, &["sh", "-c", "command -v index"]),
        (vec!["/abin/index".into()], 0)
    );
    for program in ["index", "docread"] {
        let skill = format!("/abin/skills/{program}/SKILL.md");
        assert_eq!(run(&sandbox, &["test", "-f", &skill]).1, 0, "{skill}");
    }
    assert_ne!(
        run(&sandbox, &["touch", "/abin/x"]).1,
        0,
        "/abin is read-only"
    );
    assert_ne!(
        run(&sandbox, &["rm", "-f", "/abin/index"]).1,
        0,
        "/abin/index cannot be removed"
    );

    let (lines, code) = run(
        &sandbox,
        &[
            "sh",
            "-c",
            "mkdir -p /root/docs && echo 'the borrow checker' > /root/docs/a.md \
             && cd /root && index init notes.db && index ingest notes.db docs >/dev/null \
             && index search notes.db borrow",
        ],
    );
    assert_eq!(code, 0, "{lines:?}");
    assert!(
        lines.iter().any(|line| line.contains("docs/a.md")),
        "{lines:?}"
    );

    let (lines, code) = run(&sandbox, &["docread", "/root/docs/a.md"]);
    assert_eq!(code, 0, "{lines:?}");
    assert!(
        lines.iter().any(|line| line == "the borrow checker"),
        "{lines:?}"
    );

    let (lines, code) = run(
        &sandbox,
        &["display", "run", "--", "display", "shot", "/tmp/shot.png"],
    );
    assert_eq!(code, 0, "{lines:?}");
    sandbox.remove().wait().unwrap();

    let only = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE).abin("index"))
        .wait()
        .unwrap();
    let (lines, code) = run(&only, &["ls", "-R", "/abin"]);
    assert_eq!(code, 0, "{lines:?}");
    assert!(lines.iter().any(|line| line == "index"), "{lines:?}");
    assert!(!lines.iter().any(|line| line == "docread"), "{lines:?}");
    only.remove().wait().unwrap();

    let none = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    assert_ne!(
        run(&none, &["test", "-e", "/abin/index"]).1,
        0,
        "a sandbox made with no abins has no /abin"
    );
    none.remove().wait().unwrap();
}

/// `browser` drives a page in an image of either C library with nothing of its own installed,
/// and with no network: each command a job of its own, all in the one browser the first started.
#[test]
fn browser_drives_a_page_on_either_c_library() {
    let client = common::client();
    for image in [ALPINE, DEBIAN] {
        pulled(&client, image);
        let sandbox = client
            .create_sandbox(&SandboxCreateArgs::new(image).abin("browser").network(false))
            .wait()
            .unwrap();
        let (lines, code) = run(
            &sandbox,
            &[
                "sh",
                "-c",
                "echo '<h1 id=t>before</h1><button onclick=\"t.textContent=`after`\">Go</button>' \
                 > /root/page.html",
            ],
        );
        assert_eq!(code, 0, "{image}: {lines:?}");

        let (lines, code) = run(&sandbox, &["browser", "open", "file:///root/page.html"]);
        assert_eq!(code, 0, "{image}: {lines:?}");
        let (lines, code) = run(&sandbox, &["browser", "snapshot", "-i"]);
        assert_eq!(code, 0, "{image}: {lines:?}");
        assert!(
            lines.iter().any(|line| line == r#"- button "Go" [ref=e2]"#),
            "{image}: {lines:?}"
        );
        let (lines, code) = run(&sandbox, &["browser", "click", "@e2"]);
        assert_eq!(code, 0, "{image}: {lines:?}");
        assert_eq!(
            run(&sandbox, &["browser", "get", "text", "#t"]),
            (vec!["after".into()], 0),
            "{image}"
        );
        let (lines, code) = run(&sandbox, &["browser", "screenshot", "/root/page.png"]);
        assert_eq!(code, 0, "{image}: {lines:?}");
        assert_eq!(
            run(&sandbox, &["test", "-s", "/root/page.png"]).1,
            0,
            "{image}"
        );
        let (lines, code) = run(&sandbox, &["browser", "close"]);
        assert_eq!(code, 0, "{image}: {lines:?}");
        sandbox.remove().wait().unwrap();
    }
}

/// `browser --headed` opens Chromium in a window on the screen `display` makes, where the page
/// sees no headless browser.
#[test]
fn browser_opens_a_window_on_a_display() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(
            &SandboxCreateArgs::new(ALPINE)
                .abin("browser")
                .abin("display")
                .network(false),
        )
        .wait()
        .unwrap();
    let (lines, code) = run(
        &sandbox,
        &[
            "display",
            "run",
            "--",
            "sh",
            "-c",
            "browser --headed open about:blank && browser eval navigator.userAgent \
             && browser close",
        ],
    );
    assert_eq!(code, 0, "{lines:?}");
    let agent = lines
        .iter()
        .find(|line| line.starts_with("\"Mozilla/"))
        .unwrap_or_else(|| panic!("no user agent in {lines:?}"));
    assert!(
        agent.contains(" Chrome/") && !agent.contains("Headless"),
        "{agent}"
    );
    sandbox.remove().wait().unwrap();
}

/// An OpenGL program starts on the screen `display` makes once the image has Xvfb, which
/// `display` runs in place of its own, which has no GLX: in a sandbox without a GPU, the program
/// draws with the image's Mesa, in software, rendering directly as on a desktop's X server.
/// Before, `display` says the image has none.
#[test]
fn display_runs_an_opengl_program_on_the_images_xvfb() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE).abin("display").gpu(false))
        .wait()
        .unwrap();
    let install = |packages: &str| {
        let (lines, code) = run(
            &sandbox,
            &[
                "sh",
                "-c",
                &format!("apk add --no-cache {packages} >/dev/null"),
            ],
        );
        assert_eq!(code, 0, "{lines:?}");
    };
    let glxinfo = || run(&sandbox, &["display", "run", "--", "glxinfo", "-B"]);
    let says = |lines: &[String], text: &str| lines.iter().any(|line| line.contains(text));

    install("mesa-utils mesa-dri-gallium");
    // glxinfo says it found no GLX visual, and exits 0 all the same.
    let (lines, _) = glxinfo();
    assert!(says(&lines, "the image has no Xvfb"), "{lines:?}");
    assert!(!says(&lines, "direct rendering"), "{lines:?}");

    install("xvfb");
    let (lines, code) = glxinfo();
    assert_eq!(code, 0, "{lines:?}");
    assert!(!says(&lines, "the image has no Xvfb"), "{lines:?}");
    assert!(says(&lines, "direct rendering: Yes"), "{lines:?}");
    assert!(
        says(&lines, "OpenGL renderer string: llvmpipe"),
        "{lines:?}"
    );
    sandbox.remove().wait().unwrap();
}

/// `docread` reads a PDF's table with its models, and draws text in a font the PDF does not embed
/// with the fonts beside it, not boxes: the PDF is written here, a ruled table in Helvetica.
#[test]
fn docread_reads_a_pdf_table_with_its_models() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE).abin("docread"))
        .wait()
        .unwrap();

    let rows = [
        ["Region", "Units", "Revenue"],
        ["North", "120", "4800"],
        ["South", "95", "3610"],
        ["East", "143", "5720"],
    ];
    let (top, height, left, width) = (690, 25, 72, 150);
    let bottom = top - height * rows.len();
    let mut content = String::from("BT /F1 18 Tf 72 730 Td (Units sold by region) Tj ET\n");
    for (i, row) in rows.iter().enumerate() {
        for (j, cell) in row.iter().enumerate() {
            let (x, y) = (left + 6 + width * j, top - height * i - 17);
            content += &format!("BT /F1 11 Tf {x} {y} Td ({cell}) Tj ET\n");
        }
    }
    for i in 0..=rows.len() {
        let y = top - height * i;
        content += &format!("{left} {y} m {} {y} l S\n", left + width * 3);
    }
    for j in 0..=3 {
        let x = left + width * j;
        content += &format!("{x} {top} m {x} {bottom} l S\n");
    }
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
         /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
            .to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}endstream",
            content.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned(),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (n, object) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf += &format!("{} 0 obj\n{object}\nendobj\n", n + 1);
    }
    let xref = pdf.len();
    pdf += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for offset in offsets {
        pdf += &format!("{offset:010} 00000 n \n");
    }
    pdf += &format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    );
    sandbox.write_file("root/a.pdf", pdf, None).wait().unwrap();

    let (lines, code) = run(&sandbox, &["docread", "/root/a.pdf"]);
    assert_eq!(code, 0, "{lines:?}");
    let row = |cells: &[&str]| {
        lines.iter().any(|line| {
            let found: Vec<_> = line.split('|').map(str::trim).collect();
            found.len() == cells.len() + 2 && found[1..=cells.len()] == *cells
        })
    };
    assert!(row(&rows[0]) && row(&rows[3]), "{lines:?}");
    assert!(
        !lines.iter().any(|line| line.contains("no fallback font")),
        "{lines:?}"
    );
    sandbox.remove().wait().unwrap();
}

/// `/alib` is read-only, with Vulkan for each C library; a sandbox without a GPU is given none
/// of it on `LD_LIBRARY_PATH`, and no Vulkan driver.
#[test]
#[ignore = "needs alib/ beside the server: `cargo xtask build alib`"]
fn a_sandbox_without_a_gpu_has_alib_and_is_given_none_of_it() {
    let client = common::client();
    common::alpine(&client);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(ALPINE))
        .wait()
        .unwrap();
    assert_ne!(
        run(&sandbox, &["touch", "/alib/x"]).1,
        0,
        "/alib is read-only"
    );
    sandbox.remove().wait().unwrap();

    for (image, libc) in [(ALPINE, "musl"), (DEBIAN, "glibc")] {
        pulled(&client, image);
        let sandbox = client
            .create_sandbox(&SandboxCreateArgs::new(image).gpu(false))
            .wait()
            .unwrap();
        assert_eq!(
            run(
                &sandbox,
                &[
                    "sh",
                    "-c",
                    "echo $LD_LIBRARY_PATH; echo ${VK_DRIVER_FILES:-none}"
                ],
            ),
            (vec![String::new(), "none".into()], 0),
            "{image}"
        );
        let vulkan = format!("/alib/{libc}/libvulkan.so.1");
        assert_eq!(run(&sandbox, &["test", "-f", &vulkan]).1, 0, "{image}");
        sandbox.remove().wait().unwrap();
    }
}

/// Whether `vulkaninfo --summary` printed `lines` with venus among its devices and each device
/// once. venus offers every device the host's Vulkan has, so a host can show several; a driver
/// loaded twice shows one of them twice, by the same `deviceUUID`.
fn venus_each_device_once(lines: &[String]) -> bool {
    let uuids: Vec<&str> = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| line.starts_with("deviceUUID"))
        .collect();
    let distinct: std::collections::HashSet<&str> = uuids.iter().copied().collect();
    !uuids.is_empty()
        && distinct.len() == uuids.len()
        && lines.iter().any(|line| line.contains("Venus"))
}

/// In a sandbox with a GPU, a command finds `/alib`'s libraries for the image's C library on
/// `LD_LIBRARY_PATH`, and Vulkan reaches the host's through their venus, in an image with no
/// driver of its own: Alpine's `vulkan-tools` brings the loader alone, and Debian bookworm's
/// Mesa has no venus. On x86_64 glibc's 32-bit libraries follow, and a 64-bit program still
/// sees each device once.
#[test]
#[ignore = "needs alib/ beside the server and a GPU on the host"]
fn a_gpu_sandbox_runs_vulkan_with_no_driver_in_the_image() {
    let client = common::client();
    for (image, libc, install) in [
        (ALPINE, "musl", "apk add --no-cache vulkan-tools >/dev/null"),
        (
            DEBIAN,
            "glibc",
            "apt-get update -qq && apt-get install -y -qq vulkan-tools >/dev/null",
        ),
    ] {
        pulled(&client, image);
        let sandbox = client
            .create_sandbox(&SandboxCreateArgs::new(image).gpu(true))
            .wait()
            .unwrap();
        let path = if libc == "glibc" && cfg!(target_arch = "x86_64") {
            "/alib/glibc:/alib/glibc32".to_string()
        } else {
            format!("/alib/{libc}")
        };
        assert_eq!(
            run(&sandbox, &["sh", "-c", "echo $LD_LIBRARY_PATH"]),
            (vec![path], 0),
            "{image}"
        );
        let (lines, code) = run(&sandbox, &["sh", "-c", install]);
        assert_eq!(code, 0, "{image}: {lines:?}");
        let (lines, code) = run(&sandbox, &["vulkaninfo", "--summary"]);
        assert_eq!(code, 0, "{image}: {lines:?}");
        assert!(venus_each_device_once(&lines), "{image}: {lines:?}");
        sandbox.remove().wait().unwrap();
    }
}

/// A 32-bit program in a GPU sandbox on x86_64 reaches the host's GPU through `/alib`'s 32-bit
/// venus, each device once. Debian's i386 `vulkaninfo` has no driver of its own: it takes `/alib/glibc32`'s
/// loader, passing over the 64-bit one before it on `LD_LIBRARY_PATH`, and of the two manifests
/// named that loader opens the 32-bit one alone. It needs a guest kernel that runs i386 ELF.
#[cfg(target_arch = "x86_64")]
#[test]
#[ignore = "needs alib/ beside the server and a GPU on the host"]
fn a_32_bit_program_in_a_gpu_sandbox_runs_vulkan() {
    let client = common::client();
    pulled(&client, DEBIAN);
    let sandbox = client
        .create_sandbox(&SandboxCreateArgs::new(DEBIAN).gpu(true))
        .wait()
        .unwrap();
    let install = "dpkg --add-architecture i386 && apt-get update -qq && \
        apt-get install -y -qq vulkan-tools:i386 >/dev/null";
    let (lines, code) = run(&sandbox, &["sh", "-c", install]);
    assert_eq!(code, 0, "{lines:?}");
    // The ELF class, `01` for 32-bit: the program run is the i386 one.
    let class = "od -An -tx1 -j4 -N1 /usr/bin/vulkaninfo | tr -d ' '";
    assert_eq!(run(&sandbox, &["sh", "-c", class]), (vec!["01".into()], 0));
    let (lines, code) = run(&sandbox, &["vulkaninfo", "--summary"]);
    assert_eq!(code, 0, "{lines:?}");
    assert!(venus_each_device_once(&lines), "{lines:?}");
    sandbox.remove().wait().unwrap();
}

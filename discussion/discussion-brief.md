# RustFlows Architecture Discussion Brief

## Goal

Design a Rust-based, cross-platform application for explicitly authorized remote administration of multiple desktop devices over LAN and WAN. It should combine:

1. RustDesk-like remote desktop: screen capture, video transport, decoding, display, and remote input.
2. Deskflow-like software KVM: one keyboard and mouse moves between devices using screen-edge or hotkey switching.
3. Single-screen and multi-screen operation: fullscreen/windowed remote views, multiple physical local displays, and a tiled grid of multiple remote devices.

The repository is currently empty. This task is architecture review only; do not implement code or modify files.

## Current Preferences and Constraints

- Product architecture and core logic should be owned by the project.
- Large application frameworks are not forbidden, but the user wants the freedom to maintain a downstream fork, remove unnecessary functionality, and replace unsuitable internals.
- GPUI is a candidate UI base. The preferred model is similar to `nihui/opencv-mobile`: retain useful upstream APIs and mature internals, reimplement selected modules, remove unnecessary modules, and maintain explicit local patches. A fully custom UI remains a fallback if GPUI is a poor architectural fit.
- Rust standard library, operating-system APIs, standard graphics APIs, and carefully reviewed foundational implementations are preferred over opaque application frameworks.
- Third-party forks are sources of patches, not automatically trusted build inputs. Production dependencies should be pinned and auditable.
- OpenGL/OpenCL/OpenAL were discussed, but none is a mandatory requirement. Native Metal, D3D11/DXGI, Vulkan, PipeWire, VideoToolbox, Media Foundation, and similar system APIs may be used where appropriate.
- RustDesk, Deskflow, and Lan Mouse are references, not codebases that must be merged. Their licensing must not be ignored.
- The security design should support standard Chinese cryptographic algorithms where required (SM2/SM3/SM4 through standard protocols), but must not invent modified cryptographic algorithms.
- The user is interested in reviewed hybrid or layered cryptography to reduce single-algorithm/implementation risk. Do not assume that simply encrypting twice improves security. Address algorithm agility, authenticated negotiation, downgrade prevention, key rotation, revocation, and safe migration.
- Relay servers must not be trusted with plaintext screen, keyboard, mouse, or clipboard data.
- The product must show clear authorization and connection state. Hidden control, stealth, bypassing operating-system permissions, or unauthorized access is out of scope.

## Important Design Questions

1. Recommend a concrete high-level architecture and crate/process boundaries. Decide whether the controller and agent should share one binary, use separate processes, or use a hybrid approach.
2. Assess GPUI as a downstream fork versus a custom native UI. Identify a minimal proof-of-concept that can make a go/no-go decision, especially for multiple low-copy video views. Do not assume unsupported GPUI extension APIs exist.
3. Design the software-KVM input-routing model: screen topology, DPI conversion, focus ownership, edge switching, modifier state, stuck-key prevention, IME, local escape hotkey, monitor hotplug, and disconnect cleanup.
4. Design the remote-desktop pipeline for Windows, macOS, and Linux: capture, damage handling, encode, transport, decode, rendering, backpressure, hardware acceleration, and software fallback. Explain where zero-copy is realistic and where a compatibility path is needed.
5. Recommend a LAN/WAN transport and rendezvous/relay sequence. Compare retaining an existing KVM transport during a prototype with standardizing on QUIC later. Avoid designing a custom cryptographic transport.
6. Define protocol channel priorities and versioning. Keyboard/mouse traffic must not be blocked by video or clipboard traffic.
7. Recommend a realistic security design for international and Chinese-cryptography profiles. Explain whether TLCP and QUIC can be treated as interchangeable (do not assume they can). Describe how a reviewed optional hybrid construction could be added later without making it the default MVP.
8. Identify the hardest technical risks and which ones should be tested before committing to GPUI or a custom UI.
9. Propose an incremental implementation plan with observable acceptance criteria. Start with a narrow vertical slice, then add WAN relay, multiple displays, tiled multi-device views, optimization, and compatibility features.
10. Recommend testing: unit, integration, two-machine, protocol fuzzing, malformed input, packet loss/reordering, disconnects, monitor changes, authorization failures, downgrade attempts, and performance measurements. Do not claim any tests or benchmarks have already run.

## Expected Report

Return a substantive Chinese report with these sections:

1. Executive recommendation and decisions that should be made now.
2. Proposed architecture and ownership boundaries.
3. GPUI fork versus custom UI decision, including a concrete technical spike and fallback.
4. Input/KVM and multi-monitor design.
5. Video/rendering pipeline.
6. LAN/WAN transport and relay.
7. Security, standard Chinese-cryptography support, algorithm agility, and optional hybrid cryptography.
8. Suggested repository layout and dependency-governance policy.
9. Phased roadmap with acceptance criteria and explicit non-goals for the MVP.
10. Highest-risk assumptions, unresolved tradeoffs, and recommended next actions.

Separate verified facts from assumptions. Do not invent benchmark numbers, model capabilities, GPUI APIs, platform support, licensing conclusions, or certification requirements. Where a choice depends on target platforms, say so and provide a sensible default rather than stopping for clarification.

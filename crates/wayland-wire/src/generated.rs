use crate::protocol::ProtocolSpec;
use std::sync::OnceLock;

const CORE_XML: &str = include_str!("../../../protocols/core/wayland-core.xml");
const XDG_SHELL_XML: &str = include_str!("../../../protocols/stable/xdg-shell/xdg-shell.xml");
const TEXT_INPUT_XML: &str =
    include_str!("../../../protocols/unstable/text-input/text-input-unstable-v3.xml");
const INPUT_METHOD_XML: &str =
    include_str!("../../../protocols/unstable/input-method/input-method-unstable-v2.xml");
const VIEWPORTER_XML: &str = include_str!("../../../protocols/stable/viewporter/viewporter.xml");
const PRESENTATION_XML: &str =
    include_str!("../../../protocols/stable/presentation-time/presentation-time.xml");
const FRACTIONAL_SCALE_XML: &str =
    include_str!("../../../protocols/staging/fractional-scale/fractional-scale-v1.xml");
const XDG_DECORATION_XML: &str =
    include_str!("../../../protocols/unstable/xdg-decoration/xdg-decoration-unstable-v1.xml");
const LAYER_SHELL_XML: &str =
    include_str!("../../../protocols/unstable/wlr-layer-shell/wlr-layer-shell-unstable-v1.xml");
const IDLE_INHIBIT_XML: &str =
    include_str!("../../../protocols/unstable/idle-inhibit/idle-inhibit-unstable-v1.xml");
const RELATIVE_POINTER_XML: &str =
    include_str!("../../../protocols/unstable/relative-pointer/relative-pointer-unstable-v1.xml");
const POINTER_CONSTRAINTS_XML: &str = include_str!(
    "../../../protocols/unstable/pointer-constraints/pointer-constraints-unstable-v1.xml"
);

static CORE_SPEC: OnceLock<ProtocolSpec> = OnceLock::new();

pub fn core_protocol_spec() -> &'static ProtocolSpec {
    CORE_SPEC.get_or_init(|| {
        let mut core =
            ProtocolSpec::parse(CORE_XML).expect("failed to parse core wayland protocol XML");
        let xdg =
            ProtocolSpec::parse(XDG_SHELL_XML).expect("failed to parse xdg-shell protocol XML");
        let text_input = ProtocolSpec::parse(TEXT_INPUT_XML)
            .expect("failed to parse text-input-v3 protocol XML");
        let input_method = ProtocolSpec::parse(INPUT_METHOD_XML)
            .expect("failed to parse input-method-v2 protocol XML");
        let viewporter =
            ProtocolSpec::parse(VIEWPORTER_XML).expect("failed to parse viewporter protocol XML");
        let presentation = ProtocolSpec::parse(PRESENTATION_XML)
            .expect("failed to parse presentation protocol XML");
        let fractional_scale = ProtocolSpec::parse(FRACTIONAL_SCALE_XML)
            .expect("failed to parse fractional-scale protocol XML");
        let xdg_decoration = ProtocolSpec::parse(XDG_DECORATION_XML)
            .expect("failed to parse xdg-decoration protocol XML");

        // Merge interfaces into core spec for simple lookup
        for (name, iface) in xdg.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in text_input.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in input_method.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in viewporter.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in presentation.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in fractional_scale.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in xdg_decoration.interfaces {
            core.interfaces.insert(name, iface);
        }
        core
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_core_protocol_lookup() {
        let spec = core_protocol_spec();
        assert_eq!(spec.name, "wayland");

        assert!(spec.interfaces.contains_key("wl_display"));
        assert!(spec.interfaces.contains_key("zwp_text_input_v3"));
        assert!(spec.interfaces.contains_key("wp_viewporter"));
        assert!(spec.interfaces.contains_key("wp_presentation"));
        assert!(spec.interfaces.contains_key("wp_fractional_scale_v1"));
        assert!(spec.interfaces.contains_key("zxdg_toplevel_decoration_v1"));
    }
}
const XDG_OUTPUT_XML: &str = include_str!("../../../protocols/stable/xdg-output/xdg-output.xml");
const WLR_OUTPUT_MANAGEMENT_XML: &str = include_str!(
    "../../../protocols/unstable/wlr-output-management/wlr-output-management-unstable-v1.xml"
);
const WLR_SCREENCOPY_XML: &str =
    include_str!("../../../protocols/unstable/wlr-screencopy/wlr-screencopy-unstable-v1.xml");
const EXT_IMAGE_COPY_CAPTURE_XML: &str =
    include_str!("../../../protocols/staging/ext-image-copy-capture/ext-image-copy-capture-v1.xml");

static P12_SPEC: OnceLock<ProtocolSpec> = OnceLock::new();

pub fn p12_protocol_spec() -> &'static ProtocolSpec {
    P12_SPEC.get_or_init(|| {
        let mut core = core_protocol_spec().clone();
        let xdg_out = ProtocolSpec::parse(XDG_OUTPUT_XML).expect("failed to parse xdg-output");
        let wlr_out = ProtocolSpec::parse(WLR_OUTPUT_MANAGEMENT_XML)
            .expect("failed to parse wlr-output-management");
        let wlr_screen =
            ProtocolSpec::parse(WLR_SCREENCOPY_XML).expect("failed to parse wlr-screencopy");
        let ext_image = ProtocolSpec::parse(EXT_IMAGE_COPY_CAPTURE_XML)
            .expect("failed to parse ext-image-copy-capture");

        for (name, iface) in xdg_out.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in wlr_out.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in wlr_screen.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in ext_image.interfaces {
            core.interfaces.insert(name, iface);
        }
        core
    })
}

static P13_SPEC: OnceLock<ProtocolSpec> = OnceLock::new();

pub fn p13_protocol_spec() -> &'static ProtocolSpec {
    P13_SPEC.get_or_init(|| {
        let mut core = p12_protocol_spec().clone();
        let layer_shell =
            ProtocolSpec::parse(LAYER_SHELL_XML).expect("failed to parse layer-shell");
        let idle_inhibit =
            ProtocolSpec::parse(IDLE_INHIBIT_XML).expect("failed to parse idle-inhibit");
        let relative_pointer =
            ProtocolSpec::parse(RELATIVE_POINTER_XML).expect("failed to parse relative-pointer");
        let pointer_constraints = ProtocolSpec::parse(POINTER_CONSTRAINTS_XML)
            .expect("failed to parse pointer-constraints");

        for (name, iface) in layer_shell.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in idle_inhibit.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in relative_pointer.interfaces {
            core.interfaces.insert(name, iface);
        }
        for (name, iface) in pointer_constraints.interfaces {
            core.interfaces.insert(name, iface);
        }
        const P1_P2_STAGING_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<protocol name="cosm_xwin_p1_p2_staging">
  <interface name="wp_single_pixel_buffer_manager_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="create_u32_rgba_buffer">
      <arg name="id" type="new_id" interface="wl_buffer"/>
      <arg name="r" type="uint"/>
      <arg name="g" type="uint"/>
      <arg name="b" type="uint"/>
      <arg name="a" type="uint"/>
    </request>
  </interface>
  <interface name="wp_alpha_modifier_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="get_surface">
      <arg name="id" type="new_id" interface="wp_alpha_modifier_surface_v1"/>
      <arg name="surface" type="object" interface="wl_surface"/>
    </request>
  </interface>
  <interface name="wp_alpha_modifier_surface_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="set_multiplier">
      <arg name="factor" type="uint"/>
    </request>
  </interface>
  <interface name="wp_content_type_manager_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="get_surface_content_type">
      <arg name="id" type="new_id" interface="wp_content_type_v1"/>
      <arg name="surface" type="object" interface="wl_surface"/>
    </request>
  </interface>
  <interface name="wp_content_type_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="set_content_type">
      <arg name="content_type" type="uint"/>
    </request>
  </interface>
  <interface name="wp_tearing_control_manager_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="get_tearing_control">
      <arg name="id" type="new_id" interface="wp_tearing_control_v1"/>
      <arg name="surface" type="object" interface="wl_surface"/>
    </request>
  </interface>
  <interface name="wp_tearing_control_v1" version="1">
    <request name="set_presentation_hint">
      <arg name="hint" type="uint"/>
    </request>
    <request name="destroy" type="destructor"/>
  </interface>
  <interface name="wp_fifo_manager_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="get_fifo">
      <arg name="id" type="new_id" interface="wp_fifo_v1"/>
      <arg name="surface" type="object" interface="wl_surface"/>
    </request>
  </interface>
  <interface name="wp_fifo_v1" version="1">
    <request name="set_barrier"/>
    <request name="wait_barrier"/>
    <request name="destroy" type="destructor"/>
  </interface>
  <interface name="wp_commit_timing_manager_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="get_timer">
      <arg name="id" type="new_id" interface="wp_commit_timer_v1"/>
      <arg name="surface" type="object" interface="wl_surface"/>
    </request>
  </interface>
  <interface name="wp_commit_timer_v1" version="1">
    <request name="set_timestamp">
      <arg name="tv_sec_hi" type="uint"/>
      <arg name="tv_sec_lo" type="uint"/>
      <arg name="tv_nsec" type="uint"/>
    </request>
    <request name="destroy" type="destructor"/>
  </interface>
  <interface name="xdg_activation_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="get_activation_token">
      <arg name="id" type="new_id" interface="xdg_activation_token_v1"/>
    </request>
    <request name="activate">
      <arg name="token" type="string"/>
      <arg name="surface" type="object" interface="wl_surface"/>
    </request>
  </interface>
  <interface name="xdg_activation_token_v1" version="1">
    <request name="set_serial">
      <arg name="serial" type="uint"/>
      <arg name="seat" type="object" interface="wl_seat"/>
    </request>
    <request name="set_app_id">
      <arg name="app_id" type="string"/>
    </request>
    <request name="set_surface">
      <arg name="surface" type="object" interface="wl_surface"/>
    </request>
    <request name="commit"/>
    <request name="destroy" type="destructor"/>
    <event name="done">
      <arg name="token" type="string"/>
    </event>
  </interface>
  <interface name="wp_cursor_shape_manager_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="get_pointer">
      <arg name="cursor_shape_device" type="new_id" interface="wp_cursor_shape_device_v1"/>
      <arg name="pointer" type="object" interface="wl_pointer"/>
    </request>
    <request name="get_tablet_tool_v2">
      <arg name="cursor_shape_device" type="new_id" interface="wp_cursor_shape_device_v1"/>
      <arg name="tablet_tool" type="object"/>
    </request>
  </interface>
  <interface name="wp_cursor_shape_device_v1" version="1">
    <request name="destroy" type="destructor"/>
    <request name="set_shape">
      <arg name="serial" type="uint"/>
      <arg name="shape" type="uint"/>
    </request>
  </interface>
  <interface name="zwp_primary_selection_device_manager_v1" version="1">
    <request name="create_source">
      <arg name="id" type="new_id" interface="zwp_primary_selection_source_v1"/>
    </request>
    <request name="get_device">
      <arg name="id" type="new_id" interface="zwp_primary_selection_device_v1"/>
      <arg name="seat" type="object" interface="wl_seat"/>
    </request>
    <request name="destroy" type="destructor"/>
  </interface>
  <interface name="zwp_primary_selection_source_v1" version="1">
    <request name="offer">
      <arg name="mime_type" type="string"/>
    </request>
    <request name="destroy" type="destructor"/>
  </interface>
  <interface name="zwp_primary_selection_device_v1" version="1">
    <request name="set_selection">
      <arg name="source" type="object" interface="zwp_primary_selection_source_v1" allow-null="true"/>
      <arg name="serial" type="uint"/>
    </request>
    <request name="destroy" type="destructor"/>
  </interface>
</protocol>"#;
        let p1_p2 =
            ProtocolSpec::parse(P1_P2_STAGING_XML).expect("failed to parse p1/p2 staging xml");
        for (name, iface) in p1_p2.interfaces {
            core.interfaces.insert(name, iface);
        }
        core
    })
}

#[cfg(test)]
mod p12_tests {
    use super::*;

    #[test]
    fn test_p12_protocol_lookup() {
        let spec = p12_protocol_spec();
        assert!(spec.interfaces.contains_key("zxdg_output_manager_v1"));
        assert!(spec.interfaces.contains_key("zwlr_output_manager_v1"));
        assert!(spec.interfaces.contains_key("zwlr_screencopy_manager_v1"));
        assert!(spec.interfaces.contains_key("ext_image_copy_capture_manager_v1"));
    }

    #[test]
    fn test_p13_protocol_lookup() {
        let spec = p13_protocol_spec();
        assert!(spec.interfaces.contains_key("zwlr_layer_shell_v1"));
        assert!(spec.interfaces.contains_key("zwp_idle_inhibit_manager_v1"));
        assert!(spec.interfaces.contains_key("zwp_relative_pointer_manager_v1"));
        assert!(spec.interfaces.contains_key("zwp_pointer_constraints_v1"));
    }
}

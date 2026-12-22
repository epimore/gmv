pub const FILE_DESCRIPTOR_SET: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/gmv_protocol_descriptor.bin"));

pub mod common {
    pub mod v1 {
        tonic::include_proto!("gmv.common.v1");
    }
}

pub mod guard {
    pub mod v1 {
        tonic::include_proto!("gmv.guard.v1");
    }
}

pub mod session {
    pub mod onvif {
        pub mod v1 {
            tonic::include_proto!("gmv.session.onvif.v1");
        }
    }

    pub mod v1 {
        tonic::include_proto!("gmv.session.v1");
    }
}

pub mod stream {
    pub mod v1 {
        tonic::include_proto!("gmv.stream.v1");
    }
}

pub mod avai {
    pub mod feedback {
        pub mod v1 {
            tonic::include_proto!("gmv.avai.feedback.v1");
        }
    }

    pub mod v1 {
        tonic::include_proto!("gmv.avai.v1");
    }

    pub mod model_management {
        pub mod v1 {
            tonic::include_proto!("gmv.avai.model_management.v1");
        }
    }

    pub mod external_provider {
        pub mod v1 {
            tonic::include_proto!("gmv.avai.external_provider.v1");
        }
    }
}

pub mod gmv_center_agent {
    #[allow(clippy::large_enum_variant)]
    pub mod v1 {
        tonic::include_proto!("gmv.center_agent.v1");
    }
}

pub mod gmv_center_agent_mqtt;

pub mod component_management {
    pub mod v1 {
        tonic::include_proto!("gmv.component_management.v1");
    }
}

//! Pin the v1 frame layout independently of the Rust API rename.
use msgtrans::Packet;

#[test]
fn metadata_is_opaque_and_separate_from_privchat_body() {
    let body = vec![0, 255, 1, 0];
    let mut packet = Packet::one_way(7, body.clone());
    assert_eq!(packet.metadata_length(), 0);
    let plain = packet.try_encode().unwrap();
    let context = b"route:abc";
    packet.set_metadata(context.to_vec());
    let frame = packet.try_encode().unwrap();
    assert_eq!(&frame[8..10], &[0, 9]);
    assert_eq!(&frame[16..25], context);
    assert_eq!(&frame[25..], &plain[16..]);
    let decoded = Packet::decode_exact(&frame).unwrap();
    assert_eq!(decoded.metadata(), context);
    assert_eq!(decoded.payload(), body.as_slice());
}

#[test]
fn metadata_does_not_wrap_at_u16_boundary() {
    let mut packet = Packet::one_way(1, vec![]);
    packet.set_metadata(vec![0; 65535]);
    assert!(packet.try_encode().is_ok());
    packet.set_metadata(vec![0; 65536]);
    assert!(packet.try_encode().is_err());
}

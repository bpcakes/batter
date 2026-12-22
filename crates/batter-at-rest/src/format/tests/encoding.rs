use super::*;

#[test]
fn nested_lengths_bytes_and_exact_capacity_match_v1_for_every_key_id_size() {
    let desc = descriptor();
    let desc_bytes = desc.encode();
    assert_eq!(
        desc_bytes.capacity(),
        desc_bytes.len(),
        "v1 descriptor capacity must be exact"
    );

    for size in 1..=128u8 {
        let id = "k".repeat(usize::from(size));
        let wrapper = WrappedKey::new_v1(KeyId::new(&id).unwrap(), [0x22; 12], [0x33; 48]);
        let mut expected = vec![size];
        expected.extend_from_slice(id.as_bytes());
        expected.push(12);
        expected.extend_from_slice(&[0x22; 12]);
        expected.extend_from_slice(&[0, 48]);
        expected.extend_from_slice(&[0x33; 48]);
        let wrapper_bytes = wrapper.encode();
        assert_eq!(wrapper_bytes, expected, "wrapper bytes for key len {size}");
        assert_eq!(
            wrapper_bytes.capacity(),
            wrapper_bytes.len(),
            "wrapper capacity must be exact for key len {size}"
        );

        let header = Envelope::from_parts(desc.clone(), wrapper).unwrap();
        let mut frame = b"ATRE\x00\x0e\x01\x0c".to_vec();
        frame.extend_from_slice(&[0x11; 12]);
        frame.extend_from_slice(&[0, 64 + size]);
        frame.extend_from_slice(&expected);
        let header_bytes = header.encode();
        assert_eq!(header_bytes, frame, "header bytes for key len {size}");
        assert_eq!(
            header_bytes.capacity(),
            header_bytes.len(),
            "header capacity must be exact for key len {size}"
        );

        let sealed = SealedPayload::from_parts(header.clone(), vec![0x44; 257]).unwrap();
        let mut composite = b"ATRS".to_vec();
        composite.extend_from_slice(&[0, 86 + size]);
        composite.extend_from_slice(&frame);
        composite.extend_from_slice(&[0, 0, 1, 1]);
        composite.extend_from_slice(&[0x44; 257]);
        let sealed_bytes = sealed.encode();
        assert_eq!(
            sealed_bytes, composite,
            "composite bytes for key len {size}"
        );
        assert_eq!(
            sealed_bytes.capacity(),
            sealed_bytes.len(),
            "composite capacity must be exact for key len {size}"
        );

        let tag_only = SealedPayload::from_parts(header, vec![0x55; TAG_BYTES])
            .unwrap()
            .encode();
        assert_eq!(
            tag_only.capacity(),
            tag_only.len(),
            "tag-only composite capacity must be exact for key len {size}"
        );
    }
}

#[test]
fn nested_lengths_bytes_and_exact_capacity_match_v2_for_every_key_id_size() {
    let desc = ContentDescriptor::new_v2([0x11; 12], [0x66; 32]);
    let mut expected_desc = vec![2, 12];
    expected_desc.extend_from_slice(&[0x11; 12]);
    expected_desc.push(32);
    expected_desc.extend_from_slice(&[0x66; 32]);
    let desc_bytes = desc.encode();
    assert_eq!(desc_bytes, expected_desc, "v2 descriptor bytes");
    assert_eq!(
        desc_bytes.capacity(),
        desc_bytes.len(),
        "v2 descriptor capacity must be exact"
    );

    for size in 1..=128u8 {
        let id = "k".repeat(usize::from(size));
        let wrapper =
            WrappedKey::new_v2(KeyId::new(&id).unwrap(), [0x55; 32], [0x22; 12], [0x33; 48]);
        let mut expected = vec![size];
        expected.extend_from_slice(id.as_bytes());
        expected.push(32);
        expected.extend_from_slice(&[0x55; 32]);
        expected.push(12);
        expected.extend_from_slice(&[0x22; 12]);
        expected.extend_from_slice(&[0, 48]);
        expected.extend_from_slice(&[0x33; 48]);
        let wrapper_bytes = wrapper.encode();
        assert_eq!(
            wrapper_bytes, expected,
            "v2 wrapper bytes for key len {size}"
        );
        assert_eq!(
            wrapper_bytes.capacity(),
            wrapper_bytes.len(),
            "v2 wrapper capacity must be exact for key len {size}"
        );

        let header = Envelope::from_parts(desc.clone(), wrapper).unwrap();
        let wrapper_len = u16::from(97_u8) + u16::from(size);
        let mut frame = b"ATRE\x00\x2f".to_vec();
        frame.extend_from_slice(&expected_desc);
        frame.extend_from_slice(&wrapper_len.to_be_bytes());
        frame.extend_from_slice(&expected);
        let header_bytes = header.encode();
        assert_eq!(header_bytes, frame, "v2 header bytes for key len {size}");
        assert_eq!(
            header_bytes.capacity(),
            header_bytes.len(),
            "v2 header capacity must be exact for key len {size}"
        );

        let sealed = SealedPayload::from_parts(header.clone(), vec![0x44; 257]).unwrap();
        let header_len = u16::try_from(frame.len()).unwrap();
        let mut composite = b"ATRS".to_vec();
        composite.extend_from_slice(&header_len.to_be_bytes());
        composite.extend_from_slice(&frame);
        composite.extend_from_slice(&[0, 0, 1, 1]);
        composite.extend_from_slice(&[0x44; 257]);
        let sealed_bytes = sealed.encode();
        assert_eq!(
            sealed_bytes, composite,
            "v2 composite bytes for key len {size}"
        );
        assert_eq!(
            sealed_bytes.capacity(),
            sealed_bytes.len(),
            "v2 composite capacity must be exact for key len {size}"
        );

        let tag_only = SealedPayload::from_parts(header, vec![0x55; TAG_BYTES])
            .unwrap()
            .encode();
        assert_eq!(
            tag_only.capacity(),
            tag_only.len(),
            "v2 tag-only composite capacity must be exact for key len {size}"
        );
    }
}

fn assert_encode_into_in_place(
    prefix: &[u8],
    expected: &[u8],
    encoded_len: usize,
    label: &str,
    encode_into: impl FnOnce(&mut Vec<u8>),
) {
    let mut buffer = Vec::with_capacity(prefix.len() + encoded_len);
    buffer.extend_from_slice(prefix);
    let original_ptr = buffer.as_ptr();
    encode_into(&mut buffer);
    assert!(
        std::ptr::eq(buffer.as_ptr(), original_ptr),
        "{label} encode_into reallocated"
    );
    assert_eq!(
        buffer.capacity(),
        buffer.len(),
        "{label} buffer capacity drifted"
    );
    assert_eq!(
        &buffer[..prefix.len()],
        prefix,
        "{label} encode_into altered destination prefix"
    );
    assert_eq!(
        &buffer[prefix.len()..],
        expected,
        "{label} encode_into appended mismatched bytes"
    );
}

#[test]
fn encode_into_preserves_prefix_without_reallocation_for_v1_and_v2() {
    let prefix = b"retained-prefix-bytes";
    let desc_v1 = descriptor();
    let desc_v2 = ContentDescriptor::new_v2([0x11; 12], [0x66; 32]);
    assert_encode_into_in_place(
        prefix,
        &desc_v1.encode(),
        desc_v1.encoded_len(),
        "v1 descriptor",
        |buf| desc_v1.encode_into(buf),
    );
    assert_encode_into_in_place(
        prefix,
        &desc_v2.encode(),
        desc_v2.encoded_len(),
        "v2 descriptor",
        |buf| desc_v2.encode_into(buf),
    );

    for size in [1usize, 12, MAX_KEY_ID_BYTES] {
        let id = "k".repeat(size);
        let wrapper_v1 = WrappedKey::new_v1(KeyId::new(&id).unwrap(), [0x22; 12], [0x33; 48]);
        assert_encode_into_in_place(
            prefix,
            &wrapper_v1.encode(),
            wrapper_v1.encoded_len(),
            &format!("v1 wrapper len {size}"),
            |buf| wrapper_v1.encode_into(buf),
        );
        let header_v1 = Envelope::from_parts(desc_v1.clone(), wrapper_v1).unwrap();
        assert_encode_into_in_place(
            prefix,
            &header_v1.encode(),
            header_v1.encoded_len(),
            &format!("v1 envelope len {size}"),
            |buf| header_v1.encode_into(buf),
        );

        let wrapper_v2 =
            WrappedKey::new_v2(KeyId::new(&id).unwrap(), [0x55; 32], [0x22; 12], [0x33; 48]);
        assert_encode_into_in_place(
            prefix,
            &wrapper_v2.encode(),
            wrapper_v2.encoded_len(),
            &format!("v2 wrapper len {size}"),
            |buf| wrapper_v2.encode_into(buf),
        );
        let header_v2 = Envelope::from_parts(desc_v2.clone(), wrapper_v2).unwrap();
        assert_encode_into_in_place(
            prefix,
            &header_v2.encode(),
            header_v2.encoded_len(),
            &format!("v2 envelope len {size}"),
            |buf| header_v2.encode_into(buf),
        );
    }
}

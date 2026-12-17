use super::*;

#[test]
fn nested_lengths_bytes_and_exact_capacity_match_v1_for_every_key_id_size() {
    for size in 1..=128u8 {
        let id = "k".repeat(usize::from(size));
        let wrapper = WrappedKey::new(KeyId::new(&id).unwrap(), [0x22; 12], [0x33; 48]);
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

        let header = Envelope::from_parts(descriptor(), wrapper);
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
fn encode_into_preserves_prefix_without_reallocation() {
    let prefix = b"retained-prefix-bytes";
    for size in [1usize, 12, MAX_KEY_ID_BYTES] {
        let id = "k".repeat(size);
        let wrapper = WrappedKey::new(KeyId::new(&id).unwrap(), [0x22; 12], [0x33; 48]);
        let expected_wrapper = wrapper.encode();
        let mut buffer = Vec::with_capacity(prefix.len() + wrapper.encoded_len());
        buffer.extend_from_slice(prefix);
        let original_ptr = buffer.as_ptr();
        wrapper.encode_into(&mut buffer);
        assert!(
            std::ptr::eq(buffer.as_ptr(), original_ptr),
            "wrapper encode_into reallocated for key len {size}"
        );
        assert_eq!(
            buffer.capacity(),
            buffer.len(),
            "wrapper buffer capacity drifted for key len {size}"
        );
        assert_eq!(
            &buffer[..prefix.len()],
            prefix,
            "wrapper encode_into altered destination prefix"
        );
        assert_eq!(
            &buffer[prefix.len()..],
            expected_wrapper.as_slice(),
            "wrapper encode_into appended mismatched bytes"
        );

        let header = Envelope::from_parts(descriptor(), wrapper);
        let expected_header = header.encode();
        let mut buffer = Vec::with_capacity(prefix.len() + header.encoded_len());
        buffer.extend_from_slice(prefix);
        let original_ptr = buffer.as_ptr();
        header.encode_into(&mut buffer);
        assert!(
            std::ptr::eq(buffer.as_ptr(), original_ptr),
            "envelope encode_into reallocated for key len {size}"
        );
        assert_eq!(
            buffer.capacity(),
            buffer.len(),
            "envelope buffer capacity drifted for key len {size}"
        );
        assert_eq!(
            &buffer[..prefix.len()],
            prefix,
            "envelope encode_into altered destination prefix"
        );
        assert_eq!(
            &buffer[prefix.len()..],
            expected_header.as_slice(),
            "envelope encode_into appended mismatched bytes"
        );
    }
}

use crate::Error;

pub(super) struct Decoder<'a> {
    remaining: &'a [u8],
}

impl<'a> Decoder<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self { remaining: bytes }
    }

    pub(super) fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    pub(super) fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_be_bytes(self.array()?))
    }

    pub(super) fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.array()?))
    }

    pub(super) fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.take(N)?
            .try_into()
            .map_err(|_| Error::MalformedEncoding)
    }

    pub(super) fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        if length > self.remaining.len() {
            return Err(Error::MalformedEncoding);
        }
        let (value, remaining) = self.remaining.split_at(length);
        self.remaining = remaining;
        Ok(value)
    }

    pub(super) fn magic(&mut self, expected: &[u8]) -> Result<(), Error> {
        if self.take(expected.len())? != expected {
            return Err(Error::MalformedEncoding);
        }
        Ok(())
    }

    pub(super) fn decode_length_prefixed_u16<T>(
        &mut self,
        decode: impl FnOnce(&'a [u8]) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let length = usize::from(self.u16()?);
        let bytes = self.take(length)?;
        decode(bytes).map_err(|error| match error {
            Error::TrailingData => Error::MalformedEncoding,
            other => other,
        })
    }

    pub(super) fn finish(self) -> Result<(), Error> {
        if !self.remaining.is_empty() {
            return Err(Error::TrailingData);
        }
        Ok(())
    }
}

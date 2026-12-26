wit_bindgen::generate!({ world: "probe" });

struct Probe;

impl Guest for Probe {
    async fn roundtrip(
        value: u32,
    ) -> (
        wit_bindgen::StreamReader<u32>,
        wit_bindgen::FutureReader<bool>,
    ) {
        let reply = reply(value).await;
        let (mut sender, reader) = wit_stream::new::<u32>();
        let (completion, result) = wit_future::new(|| false);
        wit_bindgen::spawn_local(async move {
            let all_written = sender
                .write_all(vec![reply, reply + 1, reply + 2])
                .await
                .is_empty();
            drop(sender);
            let _ = completion.write(all_written).await;
        });
        (reader, result)
    }

    async fn read_package(name: String) -> Result<Vec<u8>, String> {
        use wasip3::filesystem::{
            preopens,
            types::{DescriptorFlags, OpenFlags, PathFlags},
        };

        let (directory, _) = preopens::get_directories()
            .into_iter()
            .find(|(_, path)| path == "/package")
            .ok_or("missing /package")?;
        let descriptor = directory
            .open_at(
                PathFlags::empty(),
                name,
                OpenFlags::empty(),
                DescriptorFlags::READ,
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        let (reader, done) = descriptor.read_via_stream(0);
        let bytes = reader.collect().await;
        done.await.map_err(|error| format!("{error:?}"))?;
        Ok(bytes)
    }

    async fn write_package(name: String) -> Result<(), String> {
        use wasip3::filesystem::{
            preopens,
            types::{DescriptorFlags, OpenFlags, PathFlags},
        };

        let (directory, _) = preopens::get_directories()
            .into_iter()
            .find(|(_, path)| path == "/package")
            .ok_or("missing /package")?;
        directory
            .open_at(
                PathFlags::empty(),
                name,
                OpenFlags::CREATE,
                DescriptorFlags::WRITE,
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        Ok(())
    }

    async fn get_http(authority: String) -> Result<Vec<u8>, String> {
        use wasip3::http::{
            client,
            types::{Fields, Request, Response, Scheme},
        };

        let (_, trailers) = wasip3::wit_future::new(|| Ok(None));
        let (request, uploaded) = Request::new(Fields::new(), None, trailers, None);
        request
            .set_scheme(Some(&Scheme::Http))
            .map_err(|()| "scheme")?;
        request
            .set_authority(Some(&authority))
            .map_err(|()| "authority")?;
        request
            .set_path_with_query(Some("/probe"))
            .map_err(|()| "path")?;
        let response = client::send(request)
            .await
            .map_err(|error| format!("{error:?}"))?;
        if response.get_status_code() != 200 {
            return Err(format!(
                "test server returned {}",
                response.get_status_code()
            ));
        }
        let (reader, done) = Response::consume_body(response, uploaded);
        let bytes = reader.collect().await;
        done.await.map_err(|error| format!("{error:?}"))?;
        Ok(bytes)
    }
}

export!(Probe);

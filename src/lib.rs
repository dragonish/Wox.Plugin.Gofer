use wox_plugin::{
    export_wox_plugin, Context, CopyParams, PluginResult, Query, QueryResponse, QueryResult,
    QueryResultTail, WoxApi, WoxImage, WoxPlugin, WoxPreview,
};

#[derive(Default)]
struct HelloPlugin;

impl WoxPlugin for HelloPlugin {
    fn query(&mut self, ctx: &Context, api: &WoxApi, query: Query) -> PluginResult<QueryResponse> {
        let search = query.search.trim().to_string();
        let title = if search.is_empty() {
            "Hello World".to_string()
        } else {
            format!("Hello World {search}")
        };

        let action_search = search.clone();
        let action = api.action(ctx, "Copy", move |ctx, api, _| {
            api.copy(ctx, CopyParams::text(action_search.clone()));
        });

        let result = QueryResult::new(title)
            .with_subtitle("This is a subtitle")
            .with_icon(WoxImage::relative_path("images/app.svg"))
            .with_preview(WoxPreview::text("This is a preview"))
            .with_tails(vec![QueryResultTail::text("This is a tail")])
            .with_actions(vec![action]);

        Ok(QueryResponse::from_results(vec![result]))
    }
}

export_wox_plugin!(HelloPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    fn query(search: &str) -> QueryResponse {
        let mut plugin = HelloPlugin;
        plugin
            .query(
                &Context::default(),
                &WoxApi,
                Query {
                    search: search.to_string(),
                    ..Default::default()
                },
            )
            .expect("query should succeed")
    }

    #[test]
    fn empty_search_returns_hello_world() {
        let response = query("");
        assert_eq!(response.results.len(), 1);
        assert_eq!(response.results[0].title, "Hello World");
    }

    #[test]
    fn search_is_appended_to_the_title() {
        let response = query("Wox");
        assert_eq!(response.results[0].title, "Hello World Wox");
        assert_eq!(response.results[0].sub_title, "This is a subtitle");
    }
}

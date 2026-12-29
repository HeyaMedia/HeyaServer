/// The account that the values of a call name, or its key, before they are checked.
pub fn asker(text: &str) -> (Option<String>, Option<Vec<u8>>) {
    let params: Vec<_> = super::form(text).collect();
    let get = |name: &str| {
        params
            .iter()
            .find(|(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| value.as_str())
    };
    let key = get("apiKey");
    (
        get("u")
            .filter(|name| !name.contains('\0'))
            .map(str::to_owned),
        key.map(|key| crate::account::App::Subsonic.digest(key)),
    )
}

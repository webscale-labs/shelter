{
  inputs = {
    api = {
      url = "git+file:///tmp/lk/api";
      inputs.lib.follows = "lib";
      inputs.core.inputs.utils.follows = "utils";
    };
    lib.url = "git+file:///tmp/lk/lib";
    other.url = "git+file:///tmp/lk/other";
    other.inputs.core.follows = "api/core";
    utils.url = "git+file:///tmp/lk/utils";
  };
  outputs = _: { };
}
